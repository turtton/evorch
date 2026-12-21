//! One ledger-owned blocking worker per Job. No file copy, Win32 wait or
//! package cleanup on the async executor, including cancellation and Drop.
mod edits;
use super::{
    IsolatedProcess, Workspace,
    directory::{Directory, External, GitAccess},
};
use crate::{
    ScratchRoot, SpawnLedger,
    ledger::{Admission, ChildEntry, ChildKind, SpawnError},
    owned::{OwnedGroup, OwnedPtyMaster},
};
pub use edits::EditOutcome;
use edits::{Control, Permit};
use std::{
    io,
    mem::ManuallyDrop,
    os::windows::{io::OwnedHandle, process::ExitStatusExt},
    process::ExitStatus,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use tokio::{
    process::{ChildStderr, ChildStdin, ChildStdout},
    sync::{Semaphore, oneshot, watch},
};
use windows_security::{
    appcontainer::{PendingEdit, Preparation, Session},
    job::{Host, IssueCommand, Pipes, ProcessGroup, Retired},
};

// Each in-flight launch has one bounded disk snapshot, a profile and one
// blocking owner. Bound this across runs too, including abandoned requests.
static SLOTS: Semaphore = Semaphore::const_new(4);

fn reserve_slot() -> io::Result<tokio::sync::SemaphorePermit<'static>> {
    SLOTS
        .try_acquire()
        .map_err(|_| io::Error::other("Windows isolation is at capacity"))
}
enum Streams {
    Pipes(Pipes),
    Terminal(ProcessGroup, OwnedPtyMaster),
}

impl Streams {
    fn group(&self) -> &ProcessGroup {
        match self {
            Self::Pipes(pipes) => &pipes.group,
            Self::Terminal(group, _) => group,
        }
    }
}

type Ready = oneshot::Sender<io::Result<Streams>>;
type Done = oneshot::Sender<io::Result<ExitStatus>>;

#[derive(Debug, Clone, thiserror::Error)]
#[error("Windows sandbox retirement could not be confirmed ({kind:?}): {0}", kind = .0.kind())]
pub(crate) struct Unconfirmed(#[source] Arc<io::Error>);

fn unconfirmed(error: io::Error) -> io::Error {
    io::Error::other(Unconfirmed(Arc::new(error)))
}

// A cached wait must retain the original retirement failure, including
// the marker used by the launch fence. Do not wrap it again on every read.
fn wait_error(error: &io::Error) -> io::Error {
    if let Some(proof) = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<Unconfirmed>())
    {
        return io::Error::other(proof.clone());
    }
    if crate::owned::launch_cleanup_unconfirmed(error) {
        return unconfirmed(io::Error::new(error.kind(), error.to_string()));
    }
    match error.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(error.kind(), error.to_string()),
    }
}

// Both the worker and the suspended child need admission. A closed
// fence at either point proves that the target was never resumed.
fn admit_before_resume(ledger: &SpawnLedger) -> io::Result<Admission<'_>> {
    ledger.admit().map_err(|error| match error {
        SpawnError::Fenced => io::Error::new(io::ErrorKind::Interrupted, error),
        SpawnError::Io(error) => error,
    })
}

struct Launch {
    ledger: SpawnLedger,
    cancel: watch::Receiver<bool>,
    deadline: Option<Instant>,
    ready: Option<Ready>,
    done: Done,
    stop: Arc<Control>,
    permit: Option<Permit>,
}

impl IsolatedProcess {
    fn pin_project(&self) -> io::Result<Vec<std::fs::File>> {
        let project = self.workspace.pin()?;
        if self.purpose.is_replay() {
            windows_security::relative::verify_private_directory(
                project.last().ok_or(io::ErrorKind::PermissionDenied)?,
            )?;
        }
        Ok(project)
    }

    /// Check the snapshot, images and arguments on a blocking worker. No
    /// subprocess is created, and the eventual run stages its own fresh inputs.
    pub(crate) fn check_replay_verifier(
        self,
        cancel: &watch::Receiver<bool>,
        deadline: Instant,
    ) -> io::Result<()> {
        if !matches!(self.purpose, super::Purpose::EvalVerification)
            || !matches!(&self.cwd,Directory::Project(p) if p.as_os_str().is_empty())
            || self.interactive
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let ledger = self
            .ledger
            .as_ref()
            .ok_or(io::ErrorKind::PermissionDenied)?;
        let _slot = reserve_slot()?;
        let mut check = || {
            if *cancel.borrow() || cancel.has_changed().is_err() || ledger.is_fenced() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(())
        };
        check()?;
        let _pins = self.pin_project()?;
        let staging = ScratchRoot::ephemeral()?;
        let session = Session::prepare(
            staging.parent(),
            &self.workspace.root,
            self.workspace.id,
            std::path::Path::new(""),
            self.command,
            None,
            &mut check,
        )?;
        session.retire()?.cleanup?;
        check()
    }

    /// Supply only the run's host-selected placement. Typed tools are exempt.
    #[must_use]
    pub fn with_shell_cpu(mut self, placement: Option<crate::ShellCpuPlacement>) -> Self {
        if let super::Purpose::Shell(cpu) = &mut self.purpose {
            *cpu = placement;
        }
        self
    }

    pub async fn spawn(
        self,
        job_ledger: Option<&SpawnLedger>,
        cancel: watch::Receiver<bool>,
        deadline: Option<Instant>,
        synchronous: bool,
    ) -> io::Result<Child> {
        self.launch(job_ledger, cancel, deadline, synchronous, false)
            .await
    }

    /// Only the shell supervisor can acknowledge a working stream setup.
    /// An unacknowledged launch can never publish an edit.
    pub async fn spawn_supervised(
        self,
        job_ledger: Option<&SpawnLedger>,
        cancel: watch::Receiver<bool>,
        deadline: Option<Instant>,
        synchronous: bool,
    ) -> io::Result<Child> {
        self.launch(job_ledger, cancel, deadline, synchronous, true)
            .await
    }

    async fn launch(
        self,
        job_ledger: Option<&SpawnLedger>,
        cancel: watch::Receiver<bool>,
        deadline: Option<Instant>,
        synchronous: bool,
        supervised: bool,
    ) -> io::Result<Child> {
        if self.purpose.is_replay() && (!synchronous || deadline.is_none() || job_ledger.is_none())
        {
            return Err(io::Error::other(
                "Replay requires closed stdin, a deadline and an owner",
            ));
        }
        if matches!(self.purpose, super::Purpose::Verifier)
            && (!supervised || !synchronous || deadline.is_none() || job_ledger.is_none())
        {
            return Err(io::Error::other(
                "The verifier requires a supervised synchronous job with a deadline and owner",
            ));
        }
        let ledger = match (&self.ledger, job_ledger) {
            (Some(owner), Some(job)) if !owner.same_instance(job) => {
                return Err(io::Error::other(
                    "Windows sandbox and job have different owners",
                ));
            }
            (Some(owner), _) | (None, Some(owner)) => owner.clone(),
            (None, None) => return Err(io::Error::other("Isolated jobs require a spawn ledger")),
        };
        Request::Isolated(Box::new(self), supervised)
            .spawn(ledger, cancel, deadline, synchronous)
            .await
    }
}

/// A literal host resolver authorized by the local restart target catalog.
/// Never pass arguments or executable paths supplied by a client or a tool.
pub async fn restart_resolver(
    ledger: SpawnLedger,
    argv: &[String],
    cancel: watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> io::Result<Child> {
    Request::Resolver(argv.to_owned())
        .spawn(ledger, cancel, Some(deadline.into_std()), true)
        .await
}

/// Only the issue submission service may pass its closed account or issue
/// argv here. A possible execution must never be reported as not started.
pub async fn issue_cli(
    ledger: SpawnLedger,
    command: IssueCommand,
    cancel: watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> io::Result<Child> {
    let closed = !command.piped();
    Request::Issue(command)
        .spawn(ledger, cancel, Some(deadline.into_std()), closed)
        .await
}

enum Request {
    Isolated(Box<IsolatedProcess>, bool),
    Issue(IssueCommand),
    Resolver(Vec<String>),
}

impl Request {
    async fn spawn(
        self,
        ledger: SpawnLedger,
        cancel: watch::Receiver<bool>,
        deadline: Option<Instant>,
        synchronous: bool,
    ) -> io::Result<Child> {
        let issue = matches!(self, Self::Issue(_));
        let (name, join, slot) = match self {
            Self::Isolated(..) => (
                "windows-isolation",
                "windows-isolation-join",
                Some(reserve_slot()?),
            ),
            Self::Issue(_) => ("issue-submission", "issue-submission-join", None),
            Self::Resolver(_) => ("restart-resolver", "restart-resolver-join", None),
        };
        let (ready, pending) = oneshot::channel();
        let (done, receipt) = oneshot::channel();
        let stop = Arc::<Control>::default();
        let (permit, attached) = Permit::request(&self).unzip();
        let mut launch = Launch {
            stop: stop.clone(),
            permit,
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
            let admission = admit_before_resume(&ledger)?;
            let id = admission.spawn_registered_worker_thread(name, move || {
                let outcome = launch.run(self);
                let _ = finish.send((launch, outcome));
            })?;
            let owner = ledger.clone();
            admission.spawn_worker(join, async move {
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
                            .unwrap_or_else(|| io::Error::other("missing Windows job streams"))));
                    } else {
                        let _ = launch.done.send(outcome);
                    }
                }
            });
        }
        let streams = pending
            .await
            .map_err(|_| unconfirmed(io::Error::other("Windows process owner was lost")))??;
        // At this point ResumeThread succeeded. Even a missing pipe
        // cannot prove that an issue was not sent.
        Child::attach(streams, receipt, synchronous, stop, attached)
            .await
            .map_err(|error| {
                if issue && !crate::owned::launch_cleanup_unconfirmed(&error) {
                    io::Error::other(error)
                } else {
                    error
                }
            })
    }
}

/// One blocking owner retains the directory pins from admission through
/// resume. An external cwd and a worktree metadata grant are exclusive.
struct Prepare<'a> {
    launch: &'a Launch,
    workspace: &'a Workspace,
    git_access: Option<GitAccess>,
    external: Option<External>,
}

impl Preparation for Prepare<'_> {
    fn check(&mut self) -> io::Result<()> {
        self.launch.check()?;
        if let Some(dir) = &self.external {
            drop(dir.hold()?);
        }
        Ok(())
    }

    fn authorize_tools(
        &mut self,
        directory: &windows_security::installation::Directory,
    ) -> io::Result<()> {
        self.check()?;
        if self.external.is_some() || self.git_access.is_some() || self.launch.permit.is_some() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let boundary = &self.workspace.boundary;
        for path in std::iter::once(self.workspace.root.as_path())
            .chain(boundary.scratch())
            .chain(boundary.thread_read_only.iter().map(|d| d.path()))
        {
            self.check()?;
            if directory.overlaps_existing(path)? {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(())
    }

    fn pin_git_common(&mut self, path: &std::path::Path) -> io::Result<super::Object> {
        if self.external.is_some() || self.launch.permit.is_some() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let access = self
            .git_access
            .take()
            .ok_or(io::ErrorKind::PermissionDenied)?;
        let external = access.pin(self.workspace, path)?;
        let id = external.id;
        self.external = Some(external);
        Ok(id)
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

    fn run(&mut self, plan: Request) -> io::Result<ExitStatus> {
        self.check()?;
        let mut session = match plan {
            Request::Isolated(mut shell, _) => {
                let cpu = match &shell.purpose {
                    super::Purpose::Shell(Some(placement)) => placement.prepare(self.deadline),
                    _ => None,
                };
                self.check()?;
                let _project = shell.pin_project()?;
                if let Some(permit) = &self.permit {
                    if permit.validate().is_ok() {
                        shell.command.allow_project_edits();
                    } else {
                        // A missing grant must never enable a staging write.
                        self.permit = None;
                    }
                }
                let (cwd, external) = match shell.cwd {
                    Directory::Project(path) => (path, None),
                    Directory::External(request) => {
                        (Default::default(), Some(request.pin(&shell.workspace)?))
                    }
                };
                let (root, id) = external.as_ref().map_or_else(
                    || (shell.workspace.root.clone(), shell.workspace.id),
                    |dir| (dir.root.clone(), dir.id),
                );
                let mut preparation = Prepare {
                    launch: self,
                    workspace: &shell.workspace,
                    git_access: shell.git_access,
                    external,
                };
                let staging = ScratchRoot::ephemeral()?;
                let session = Session::prepare(
                    staging.parent(),
                    &root,
                    id,
                    &cwd,
                    shell.command,
                    cpu,
                    &mut preparation,
                )?;
                let external = preparation.external;
                Running::Isolated(Box::new(Isolation {
                    purpose: shell.purpose,
                    workspace: shell.workspace,
                    external,
                    interactive: shell.interactive,
                    session,
                    staging: ManuallyDrop::new(staging),
                }))
            }
            Request::Resolver(argv) => {
                Running::Host(ChildKind::RestartResolver, Host::restart(&argv)?)
            }
            Request::Issue(command) => {
                Running::Host(ChildKind::IssueSubmission, Host::issue(command)?)
            }
        };
        let mut entry = None;
        let result = self.start(&mut session, &mut entry).and_then(|()| {
            loop {
                if self.done.is_closed() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                // A stop capability sends an immediate Job kill. If the OS
                // did not accept it, force the bounded retirement path below.
                if self.stop.stopped() {
                    return Ok(ExitStatus::from_raw(1));
                }
                match session.wait(Duration::from_secs(1)) {
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
                    result => break result.map(ExitStatus::from_raw),
                }
            }
        });
        let mut edit = Ok(None);
        let collect = self.permit.is_some() && result.as_ref().is_ok_and(ExitStatus::success);
        let mut published = Ok(true);
        let proof = session
            .retire(collect.then_some(&mut edit))
            .inspect(|retired| {
                if retired.cleanup.is_ok()
                    && let Some(permit) = self.permit.take()
                {
                    published = edit.and_then(|pending| match pending {
                        Some(edit) => permit.publish(
                            self,
                            entry.as_ref().ok_or(io::ErrorKind::Interrupted)?,
                            edit,
                        ),
                        None => Ok(true),
                    });
                }
            });
        let retired = confirm_retirement(&self.ledger, entry, proof)?;
        retired.cleanup.map_err(|e| {
            io::Error::other(format!(
                "Windows sandbox cleanup failed after confirmed retirement ({:?}): {e}",
                e.kind()
            ))
        })?;
        if !published? {
            return Ok(ExitStatus::from_raw(1));
        }
        result
    }

    fn start(&mut self, session: &mut Running, entry: &mut Option<ChildEntry>) -> io::Result<()> {
        // Resolve and verify while the ledger can still close its fence.
        // Keep both sets of directory handles through every ResumeThread.
        let project = if let Running::Isolated(active) = session {
            let project = active.workspace.pin()?;
            if let Some(permit) = &self.permit {
                permit.validate()?;
            }
            if let Some(dir) = &active.external {
                dir.validate(&active.workspace)?;
            }
            Some(project)
        } else {
            None
        };
        let admission = admit_before_resume(&self.ledger)?;
        self.check()?;
        let (kind, label, streams) = match session {
            Running::Isolated(active) => (
                active.purpose.kind(),
                active.purpose.label(),
                if active.interactive {
                    let (group, master) = active.session.start_terminal(80, 24)?;
                    Streams::Terminal(group, OwnedPtyMaster::from_terminal(master))
                } else {
                    Streams::Pipes(active.session.start()?)
                },
            ),
            Running::Host(kind, host) => (*kind, kind.as_str(), Streams::Pipes(host.start()?)),
        };
        *entry = admission.register_pty_group(kind, Some(label), streams.group());
        self.check()?;
        // Linearize cancellation with each ResumeThread, never with disk
        // access or a wait for a child. The admission covers every stage.
        let authorize = || -> io::Result<_> {
            self.check()?;
            let cancelled = self.cancel.borrow();
            if *cancelled || self.done.is_closed() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if self.deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(cancelled)
        };
        match session {
            Running::Isolated(active) => {
                active.session.resume_with(|| {
                    let generation = active.external.as_ref().map(External::hold).transpose()?;
                    let write = self.permit.as_ref().map(Permit::hold).transpose()?;
                    Ok((authorize()?, generation, write))
                })?;
            }
            Running::Host(kind, host) => {
                let _guard = authorize()?;
                if *kind == ChildKind::IssueSubmission {
                    host.resume().map_err(io::Error::other)?
                } else {
                    host.resume()?
                }
            }
        }
        drop(admission);
        drop(project);
        if let Running::Isolated(active) = session {
            active.external = None;
        }
        self.ready
            .take()
            .expect("only one launch per session")
            .send(Ok(streams))
            .map_err(|_| io::ErrorKind::Interrupted.into())
    }
}

struct Isolation {
    purpose: super::Purpose,
    interactive: bool,
    workspace: Arc<super::Workspace>,
    external: Option<External>,
    session: Session,
    // Keep the lease through uncertain retirement and unwinding. A collector
    // must not remove a stage that could still be in use.
    staging: ManuallyDrop<ScratchRoot>,
}
enum Running {
    Isolated(Box<Isolation>),
    Host(ChildKind, Host),
}

impl Running {
    fn wait(&self, timeout: Duration) -> io::Result<u32> {
        match self {
            Self::Isolated(active) => active.session.wait(timeout),
            Self::Host(_, host) => host.wait(timeout),
        }
    }
    fn retire(self, edit: Option<&mut io::Result<Option<PendingEdit>>>) -> io::Result<Retired> {
        match self {
            Self::Isolated(active) => {
                let retired = if let Some(edit) = edit {
                    let retired = active.session.retire_with_edits()?;
                    *edit = retired.edit;
                    retired.process
                } else {
                    active.session.retire()?
                };
                drop(ManuallyDrop::into_inner(active.staging));
                Ok(retired)
            }
            Self::Host(_, host) => host.retire(),
        }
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

/// The asynchronous half holds only I/O and a stop capability. The owner
/// keeps every resource needed to reap the process even if a task disappears.
pub struct Child {
    group: OwnedGroup,
    stop: Arc<Control>,
    attached: Option<mpsc::Sender<()>>,
    terminal: Option<OwnedPtyMaster>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    done: oneshot::Receiver<io::Result<ExitStatus>>,
    outcome: Option<io::Result<ExitStatus>>,
}

impl Child {
    async fn attach(
        streams: Streams,
        done: oneshot::Receiver<io::Result<ExitStatus>>,
        synchronous: bool,
        stop: Arc<Control>,
        attached: Option<mpsc::Sender<()>>,
    ) -> io::Result<Self> {
        let mut child = Self {
            group: OwnedGroup::from_isolated(streams.group().clone()),
            stop,
            attached,
            done,
            outcome: None,
            terminal: None,
            stdin: None,
            stdout: None,
            stderr: None,
        };
        let Pipes {
            input,
            output,
            error,
            ..
        } = match streams {
            Streams::Terminal(_, master) => {
                child.terminal = Some(master);
                return Ok(child);
            }
            Streams::Pipes(pipes) => pipes,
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

    /// Call once after registering the Job and setting up both I/O directions.
    pub fn acknowledge_setup(&mut self) {
        if let Some(sender) = self.attached.take() {
            let _ = sender.send(());
        }
    }

    /// Read only after waiting for the owner receipt.
    pub fn edit_outcome(&self) -> Option<EditOutcome> {
        self.stop.outcome()
    }

    /// After I/O delivery the owner sends a result only after retirement.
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
    pub fn take_terminal(&mut self) -> Option<OwnedPtyMaster> {
        self.terminal.take()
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
        drop(self.attached.take());
        if self.outcome.is_none() {
            let result = (&mut self.done).await.unwrap_or_else(|_| {
                Err(unconfirmed(io::Error::other(
                    "Windows process owner was lost",
                )))
            });
            self.outcome = Some(result);
        }
        match self.outcome.as_ref().expect("cached completion") {
            Ok(status) => Ok(*status),
            Err(error) => Err(wait_error(error)),
        }
    }
    pub fn kill(&self) -> io::Result<()> {
        if self.outcome.is_none() && self.stop.stop() {
            self.group.kill()?;
        }
        Ok(())
    }

    pub async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        self.kill()?;
        self.wait().await
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

#[cfg(test)]
mod tests;
