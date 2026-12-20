//! One ledger-owned blocking worker per Job. No file copy, Win32 wait or
//! package cleanup on the async executor, including cancellation and Drop.
use super::IsolatedShell;
use crate::{
    ScratchRoot, SpawnLedger,
    ledger::{ChildEntry, ChildKind},
    owned::OwnedGroup,
};
use std::{
    io,
    mem::ManuallyDrop,
    os::windows::{io::OwnedHandle, process::ExitStatusExt},
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    process::{ChildStderr, ChildStdin, ChildStdout},
    sync::{Semaphore, oneshot, watch},
};
use windows_security::appcontainer::{Pipes, Retired, Session};

// Each in-flight launch has one bounded disk snapshot, a profile and one
// blocking owner. Bound this across runs too, including abandoned requests.
static SLOTS: Semaphore = Semaphore::const_new(4);
type Ready = oneshot::Sender<io::Result<Pipes>>;
type Done = oneshot::Sender<io::Result<ExitStatus>>;

#[derive(Debug, thiserror::Error)]
#[error("Windows sandbox retirement could not be confirmed: {0}")]
pub(crate) struct Unconfirmed(#[source] io::Error);

fn unconfirmed(error: io::Error) -> io::Error {
    io::Error::other(Unconfirmed(error))
}

struct Launch {
    ledger: SpawnLedger,
    cancel: watch::Receiver<bool>,
    deadline: Option<Instant>,
    ready: Option<Ready>,
    done: Done,
    stop: Arc<AtomicBool>,
}

impl IsolatedShell {
    pub async fn spawn(
        self,
        job_ledger: Option<&SpawnLedger>,
        cancel: watch::Receiver<bool>,
        deadline: Option<Instant>,
        synchronous: bool,
    ) -> io::Result<Child> {
        let ledger = match (&self.ledger, job_ledger) {
            (Some(owner), Some(job)) if !owner.same_instance(job) => {
                return Err(io::Error::other(
                    "Windows sandbox and job have different owners",
                ));
            }
            (Some(owner), _) | (None, Some(owner)) => owner.clone(),
            (None, None) => return Err(io::Error::other("Isolated jobs require a spawn ledger")),
        };
        let slot = SLOTS
            .try_acquire()
            .map_err(|_| io::Error::other("Windows isolation is at capacity"))?;
        let (ready, pending) = oneshot::channel();
        let (done, receipt) = oneshot::channel();
        let stop = Arc::<AtomicBool>::default();
        let mut launch = Launch {
            stop: stop.clone(),
            ledger: ledger.clone(),
            cancel,
            deadline,
            ready: Some(ready),
            done,
        };
        // A thread retains its OS handle until joined. A separate ledger task
        // observes completion even when the caller drops both receivers. Do
        // not spend one more blocking thread waiting while the command runs.
        let (finish, finished) = oneshot::channel();
        {
            let admission = ledger.admit()?;
            let id = admission.spawn_registered_worker_thread("windows-isolation", move || {
                let outcome = launch.run(self);
                let _ = finish.send((launch, outcome));
            })?;
            let owner = ledger.clone();
            admission.spawn_worker("windows-isolation-join", async move {
                let outcome = finished.await;
                let joined = owner.join_worker_ids(&[id]).await;
                drop(slot);
                if let Ok((launch, outcome)) = outcome {
                    let outcome = joined
                        .map_err(|e| unconfirmed(io::Error::other(e)))
                        .and(outcome);
                    if let Some(ready) = launch.ready {
                        let _ = ready.send(Err(outcome
                            .err()
                            .unwrap_or_else(|| io::Error::other("missing Windows job pipes"))));
                    } else {
                        let _ = launch.done.send(outcome);
                    }
                }
            });
        }
        let pipes = pending
            .await
            .map_err(|_| unconfirmed(io::Error::other("Windows isolation owner was lost")))??;
        Child::attach(pipes, receipt, synchronous, stop).await
    }
}

impl Launch {
    fn check(&self) -> io::Result<()> {
        if *self.cancel.borrow()
            || self.cancel.has_changed().is_err()
            || self.ready.as_ref().is_some_and(Ready::is_closed)
            || self.done.is_closed()
            || self.ledger.is_fenced()
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    fn run(&mut self, plan: IsolatedShell) -> io::Result<ExitStatus> {
        self.check()?;
        plan.workspace.check()?;
        let staging = ScratchRoot::ephemeral()?;
        let mut session = Session::prepare(
            staging.parent(),
            &plan.workspace.root,
            plan.workspace.id,
            &plan.cwd,
            &mut || self.check(),
        )?;
        // Uncertain retirement retains the private area and its lease until
        // process exit, including during unwinding. No background collector
        // may remove the parent's tree while it could still be in use.
        let staging = ManuallyDrop::new(staging);
        let mut entry = None;
        let result = self.start(&mut session, &plan, &mut entry).and_then(|()| {
            loop {
                if self.done.is_closed() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                // A stop capability sends an immediate Job kill. If the OS
                // did not accept it, force the bounded retirement path below.
                if self.stop.load(Ordering::Acquire) {
                    return Ok(ExitStatus::from_raw(1));
                }
                match session.wait(Duration::from_secs(1)) {
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
                    result => break result.map(ExitStatus::from_raw),
                }
            }
        });
        let retired = confirm_retirement(&self.ledger, entry, session.retire())?;
        drop(ManuallyDrop::into_inner(staging));
        retired
            .cleanup
            .map_err(|e| io::Error::other(format!("Windows sandbox cleanup failed: {e}")))?;
        result
    }

    fn start(
        &mut self,
        session: &mut Session,
        plan: &IsolatedShell,
        entry: &mut Option<ChildEntry>,
    ) -> io::Result<()> {
        plan.workspace.check()?;
        let admission = self.ledger.admit()?;
        self.check()?;
        let pipes = session.start(plan.script.as_ref())?;
        *entry =
            admission.register_pty_group(ChildKind::ShellJob, Some("isolated-shell"), &pipes.group);
        self.check()?;
        session.resume()?;
        drop(admission);
        self.ready
            .take()
            .expect("only one launch per session")
            .send(Ok(pipes))
            .map_err(|_| io::ErrorKind::Interrupted.into())
    }
}

fn confirm_retirement(
    ledger: &SpawnLedger,
    entry: Option<ChildEntry>,
    proof: io::Result<Retired>,
) -> io::Result<Retired> {
    match proof {
        Ok(retired) => {
            if let Some(entry) = entry {
                entry.reaped();
            }
            Ok(retired)
        }
        Err(error) => {
            // Dropping an existing entry is already sticky. Verification can
            // fail after process creation but before group registration.
            if entry.is_none() {
                ledger.record_unconfirmed_unmanaged_cleanup();
            }
            Err(unconfirmed(error))
        }
    }
}

/// The asynchronous half holds only pipes and a stop capability. The owner
/// keeps every resource needed to reap the process even if a task disappears.
pub struct Child {
    group: OwnedGroup,
    stop: Arc<AtomicBool>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    done: oneshot::Receiver<io::Result<ExitStatus>>,
    outcome: Option<io::Result<ExitStatus>>,
}

impl Child {
    async fn attach(
        pipes: Pipes,
        done: oneshot::Receiver<io::Result<ExitStatus>>,
        synchronous: bool,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let Pipes {
            group,
            input,
            output,
            error,
        } = pipes;
        let mut child = Self {
            group: OwnedGroup::from_isolated(group),
            stop,
            done,
            outcome: None,
            stdin: None,
            stdout: None,
            stderr: None,
        };
        let setup = (|| {
            if !synchronous {
                child.stdin = Some(ChildStdin::from_std(OwnedHandle::from(input).into())?);
            }
            child.stdout = Some(ChildStdout::from_std(OwnedHandle::from(output).into())?);
            child.stderr = Some(ChildStderr::from_std(OwnedHandle::from(error).into())?);
            Ok::<_, io::Error>(())
        })();
        if let Err(error) = setup {
            child.kill_and_wait().await?;
            return Err(error);
        }
        Ok(child)
    }

    /// After pipe delivery the owner sends a result only after retirement.
    /// A cleanup failure can accompany a proven retirement. A lost owner,
    /// missing join or failed Job proof always carries Unconfirmed.
    pub fn retirement_confirmed(&self) -> bool {
        match self.outcome.as_ref() {
            Some(Ok(_)) => true,
            Some(Err(error)) => !crate::owned::launch_cleanup_unconfirmed(error),
            None => false,
        }
    }

    pub fn group(&self) -> &OwnedGroup {
        &self.group
    }
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.stderr.take()
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        if self.outcome.is_none() {
            let result = (&mut self.done).await.unwrap_or_else(|_| {
                Err(unconfirmed(io::Error::other(
                    "Windows isolation owner was lost",
                )))
            });
            self.outcome = Some(result);
        }
        match self.outcome.as_ref().expect("cached completion") {
            Ok(status) => Ok(*status),
            Err(error) if crate::owned::launch_cleanup_unconfirmed(error) => {
                Err(unconfirmed(io::Error::other(error.to_string())))
            }
            Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
        }
    }
    pub async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        if self.outcome.is_none() {
            self.stop.store(true, Ordering::Release);
            self.group.kill()?;
        }
        self.wait().await
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.outcome.is_none() {
            let _ = self.group.kill();
        }
    }
}

#[cfg(test)]
mod tests;
