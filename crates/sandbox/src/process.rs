//! Private non-Linux process backend. Linux ownership lives only in `owned`.

use std::io;
use std::os::unix::process::CommandExt;
#[cfg(not(target_os = "linux"))]
use std::process::Command;
#[cfg(not(target_os = "linux"))]
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, PoisonError};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};

#[cfg(not(target_os = "linux"))]
use crate::ledger::ChildEntry;

/// Start the child in a new session, which is also a new process group.
///
/// A child left in evorch's session sits in a background process group of
/// evorch's controlling terminal: reading `/dev/tty` (a git credential or ssh
/// password prompt) stops it with SIGTTIN, and it never finishes. Without a
/// controlling terminal, opening `/dev/tty` fails and the child reports the
/// error instead. The session and process group ids both equal the child's
/// pid, so killing its [`ProcessGroup`] reaches the child and every descendant
/// that stays in its group.
///
/// Do not combine this with [`CommandExt::process_group`]: the standard library
/// moves the child into the requested group before it runs pre-exec hooks, a
/// process group leader cannot start a session, and the spawn fails with
/// `EPERM`. The new session already is the child's own group.
#[cfg(not(target_os = "linux"))]
pub(crate) fn detach_from_terminal(command: &mut Command) {
    // SAFETY: between fork and exec the hook makes one async-signal-safe
    // system call and allocates nothing.
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()?;
            // Core's signalfd mask is process-local, not child policy. Normal
            // tools must remain stoppable by TERM/INT. The handoff exec path
            // deliberately does not use this ordinary child launch hook.
            let mut shutdown: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut shutdown);
            libc::sigaddset(&mut shutdown, libc::SIGINT);
            libc::sigaddset(&mut shutdown, libc::SIGTERM);
            if libc::sigprocmask(libc::SIG_UNBLOCK, &shutdown, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// evorch's launch policy for the non-Linux adapter's children.
#[cfg(not(target_os = "linux"))]
pub(crate) fn apply_launch_policy(command: &mut Command) {
    detach_from_terminal(command);
}

/// How long the retirement of an owned child waits for its killed group to be confirmed empty
/// before its launcher is reaped (macOS, ADR 0054 D2). SIGKILL ends the members; the wait only
/// observes their exits.
#[cfg(target_os = "macos")]
pub(crate) const RETIRE_CONFIRM: std::time::Duration = std::time::Duration::from_secs(10);

/// The group wait of a retirement: [`crate::group::wait_until_only`], or a test's stand-in.
#[cfg(target_os = "macos")]
pub(crate) type GroupWait =
    fn(u32, &[u32], std::time::Instant) -> Result<(), crate::group::WaitError>;

/// Kills the group `leader` leads and waits until nothing but the unreaped `leader` is left in
/// it (ADR 0053 D4, ADR 0054 D2). Blocking. Only for a caller that owns the unreaped `leader`
/// exclusively (the ledger's reaper thread), so its id still names this group and no other.
#[cfg(target_os = "macos")]
pub(crate) fn kill_and_confirm_only_leader(leader: Pid, wait: GroupWait) -> bool {
    signal_group(leader, Signal::KILL);
    only_leader_left(wait, leader.as_raw_nonzero().get().unsigned_abs())
}

/// Observes, without signalling anything, until nothing but the unreaped leader `pgid` is left
/// in its group or the retirement's deadline passes. Blocking.
#[cfg(target_os = "macos")]
pub(crate) fn only_leader_left(wait: GroupWait, pgid: u32) -> bool {
    wait(pgid, &[pgid], std::time::Instant::now() + RETIRE_CONFIRM).is_ok()
}

/// The group ids signalled through [`signal_group`], in order, each with the thread that sent
/// it, for tests that check that no signal comes from a task a cancelled wait left behind.
#[cfg(all(test, target_os = "macos"))]
pub(crate) static GROUP_SIGNALS: Mutex<Vec<(u32, std::thread::ThreadId)>> = Mutex::new(Vec::new());

#[cfg(all(test, target_os = "macos"))]
std::thread_local! {
    /// A group wait that [`ProcessGroup::new`] gives the groups this thread creates, so a test
    /// can make the confirmation of a launch that fails inside its spawn refuse.
    pub(crate) static NEW_GROUP_WAIT: std::cell::Cell<Option<GroupWait>> =
        const { std::cell::Cell::new(None) };
}

/// Sends `signal` to the group `leader` leads.
fn signal_group(leader: Pid, signal: Signal) {
    #[cfg(all(test, target_os = "macos"))]
    GROUP_SIGNALS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((
            leader.as_raw_nonzero().get().unsigned_abs(),
            std::thread::current().id(),
        ));
    let _ = rustix::process::kill_process_group(leader, signal);
}

/// What a started command still needs before it may run: on macOS the
/// launcher's handshake (ADR 0052, step 5), elsewhere nothing.
#[cfg(target_os = "macos")]
pub(crate) type Launch = crate::owned::launcher::Pending;
#[cfg(all(not(target_os = "linux"), not(target_os = "macos")))]
pub(crate) type Launch = ();

/// The process group of a child that leads its own session, shared by everything
/// that may stop it.
///
/// The group id is the leader's pid, and the kernel keeps it reserved while the
/// leader exists, including as an exited but unreaped zombie. Once the leader
/// is reaped and its descendants are gone, the id can belong to an unrelated
/// group. So the group is only ever killed before its leader is reaped: reaping
/// goes through [`kill_and_reap`](Self::kill_and_reap), which kills what is
/// left of the group, reaps, and retires the handle under one lock, and a
/// leader left to another reaper is first stopped and retired with
/// [`kill_and_release`](Self::kill_and_release). After that,
/// [`kill`](Self::kill) on any clone sends nothing.
///
#[derive(Debug, Clone)]
pub struct ProcessGroup {
    leader: Arc<Mutex<Option<Pid>>>,
    /// Whether an owner of the group asked it to stop (`kill`).
    stop_requested: Arc<std::sync::atomic::AtomicBool>,
    /// The launcher's target, stopped with the group (ADR 0052, step 5).
    #[cfg(target_os = "macos")]
    target: Arc<Mutex<Option<Arc<crate::owned::launcher::Target>>>>,
    /// The group wait that confirms the group empty before its leader is reaped.
    #[cfg(target_os = "macos")]
    confirm: GroupWait,
}

impl ProcessGroup {
    /// Start `command` on the pseudo-terminal `slave` and take the group it
    /// leads. portable-pty starts the child in a session of its own, so its pid
    /// is the group id.
    ///
    /// Used only by the private non-Linux PTY adapter. Other private non-Linux
    /// owners construct their group from the child they started themselves.
    ///
    /// # Errors
    /// The error of the pseudo-terminal's spawn.
    #[cfg(not(target_os = "macos"))]
    pub fn spawn_pty(
        slave: &dyn portable_pty::SlavePty,
        command: portable_pty::CommandBuilder,
    ) -> io::Result<(Box<dyn portable_pty::Child + Send + Sync>, Self)> {
        let child = slave.spawn_command(command).map_err(io::Error::other)?;
        let group = Self::new(child.process_id());
        Ok((child, group))
    }

    /// The group led by the child with this pid (`Child::id`). `None`, as
    /// reported by an already reaped Tokio child, is a retired group.
    pub(crate) fn new(leader: Option<u32>) -> Self {
        let leader = leader
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(Pid::from_raw);
        Self {
            leader: Arc::new(Mutex::new(leader)),
            stop_requested: Arc::default(),
            #[cfg(target_os = "macos")]
            target: Arc::default(),
            #[cfg(all(target_os = "macos", not(test)))]
            confirm: crate::group::wait_until_only,
            #[cfg(all(target_os = "macos", test))]
            confirm: NEW_GROUP_WAIT
                .with(std::cell::Cell::get)
                .unwrap_or(crate::group::wait_until_only),
        }
    }

    /// The group (and leader) id, until the leader is reaped.
    pub fn leader(&self) -> Option<Pid> {
        *self.lock()
    }

    /// Send SIGKILL to the whole group, unless its leader has been reaped.
    pub fn kill(&self) {
        self.stop_requested
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(leader) = *self.lock() {
            signal_group(leader, Signal::KILL);
        }
        self.stop_target();
    }

    /// Stops `target` together with the group from now on.
    #[cfg(target_os = "macos")]
    pub(crate) fn watch_target(&self, target: Arc<crate::owned::launcher::Target>) {
        *self.target.lock().unwrap_or_else(PoisonError::into_inner) = Some(target);
    }

    /// After the group was killed: the launcher's target has exited too.
    fn stop_target(&self) {
        #[cfg(target_os = "macos")]
        if let Some(target) = self
            .target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            target.stop();
        }
    }

    /// Whether [`kill`](Self::kill) was called on any clone of this group, as
    /// a flag a launcher's control channel reads when it is lost.
    #[cfg(target_os = "macos")]
    pub(crate) fn stop_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.stop_requested)
    }

    /// Kills the group and confirms that nothing but its unreaped leader is left in it, before
    /// the caller reaps the leader (ADR 0054 D2). Blocking. `false` when the group was not
    /// confirmed empty in time or the leader was already retired: the owner's ledger entry must
    /// then leave as unconfirmed.
    #[cfg(target_os = "macos")]
    pub(crate) fn confirm_empty(&self) -> bool {
        self.kill_members()
            .is_some_and(|pgid| only_leader_left(self.confirm, pgid))
    }

    /// Sends SIGKILL to the group under the leader's lock, as [`kill_and_reap`](Self::kill_and_reap)
    /// does, so it can never follow a reap that retired the handle; then stops the launcher's
    /// target. Returns the group id to observe, `None` once the handle is retired. Whatever
    /// waits afterwards only observes, so a wait that is abandoned midway (a cancelled future
    /// whose blocking task still runs) signals nothing after a later retirement.
    #[cfg(target_os = "macos")]
    pub(crate) fn kill_members(&self) -> Option<u32> {
        let pgid = {
            let leader = self.lock();
            let pid = (*leader)?;
            signal_group(pid, Signal::KILL);
            pid.as_raw_nonzero().get().unsigned_abs()
        };
        self.stop_target();
        Some(pgid)
    }

    /// The group wait of [`confirm_empty`](Self::confirm_empty).
    #[cfg(target_os = "macos")]
    pub(crate) const fn group_wait(&self) -> GroupWait {
        self.confirm
    }

    /// Replaces the group wait, so a test can make the confirmation fail.
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn set_group_wait(&mut self, wait: GroupWait) {
        self.confirm = wait;
    }

    /// Send SIGTERM to the whole group while the leader still reserves its id.
    pub fn terminate(&self) {
        if let Some(leader) = *self.lock() {
            signal_group(leader, Signal::TERM);
        }
    }

    /// Kill what is left of the group, then run `reap` on its exited leader.
    ///
    /// Unless `reap` reports the leader still running (`Ok(None)`), the handle
    /// retires: the reaped id is never signalled again. Call this only for an
    /// exited leader ([`has_exited`], [`wait_for_exit`]) unless the group is
    /// meant to be stopped.
    pub fn kill_and_reap<T>(
        &self,
        reap: impl FnOnce() -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        let mut leader = self.lock();
        if let Some(pid) = *leader {
            signal_group(pid, Signal::KILL);
        }
        self.stop_target();
        let reaped = reap();
        if !matches!(reaped, Ok(None)) {
            *leader = None;
        }
        reaped
    }

    /// Retire the handle without signalling, when the leader was reaped some
    /// other way or its state is unknown.
    pub fn release(&self) {
        *self.lock() = None;
    }

    /// Kill the whole group a last time and retire the handle, before the
    /// leader is handed to a reaper that cannot retire it. Once SIGKILL has
    /// reached the group, nothing in it needs another signal.
    pub fn kill_and_release(&self) {
        let mut leader = self.lock();
        if let Some(pid) = leader.take() {
            signal_group(pid, Signal::KILL);
        }
        self.stop_target();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Pid>> {
        self.leader.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether the child `leader` has exited, leaving it unreaped.
///
/// # Errors
/// Fails when `leader` is not an unreaped child of this process.
pub fn has_exited(leader: Pid) -> io::Result<bool> {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
    Ok(rustix::process::waitid(WaitId::Pid(leader), options)?.is_some())
}

/// Block until the child `leader` has exited, leaving it unreaped.
///
/// # Errors
/// Fails when `leader` is not an unreaped child of this process.
pub fn wait_for_exit(leader: Pid) -> io::Result<()> {
    loop {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        match rustix::process::waitid(WaitId::Pid(leader), options) {
            Err(rustix::io::Errno::INTR) => {}
            result => return result.map(drop).map_err(io::Error::from),
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) use legacy::GroupChild;

/// A launch's commit gate: it refuses, or runs the commit it is given (see
/// `GroupChild::spawn_gated`).
#[cfg(not(target_os = "linux"))]
pub(crate) type CommitGate<'a> = dyn Fn(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()> + 'a;

/// The non-Linux adapter's Tokio child. Kept private; Linux owners are guard-backed.
#[cfg(not(target_os = "linux"))]
mod legacy {
    use super::{ChildEntry, ExitStatus, ProcessGroup, has_exited, io, wait_for_exit};

    #[derive(Debug)]
    pub(crate) struct GroupChild {
        /// `None` only while `Drop` hands the child to the ledger's reaper.
        child: Option<tokio::process::Child>,
        group: ProcessGroup,
        entry: Option<ChildEntry>,
        /// The launcher's control channel, which carries the target's status.
        #[cfg(target_os = "macos")]
        control: crate::owned::launcher::Control,
        /// The result once the launcher was reaped, for a repeated wait.
        #[cfg(target_os = "macos")]
        finished: Option<Result<ExitStatus, String>>,
    }

    impl GroupChild {
        /// Starts `command`, which carries the launch policy, and registers its
        /// group with `register` before anything is executed (on macOS, before
        /// the launcher starts the target).
        pub(crate) fn spawn(
            command: (std::process::Command, super::Launch),
            register: impl FnOnce(&ProcessGroup) -> Option<ChildEntry>,
        ) -> io::Result<Self> {
            Self::spawn_gated(command, register, &|commit| commit())
        }

        /// [`spawn`](Self::spawn) whose commit to execute the target goes through `gate`
        /// (on macOS the launcher's acknowledgement; elsewhere nothing waits for one, so the
        /// gate only runs before the target is started and cannot stop a started process).
        /// A refusal of the gate is the launch error and nothing was executed.
        pub(crate) fn spawn_gated(
            (command, launch): (std::process::Command, super::Launch),
            register: impl FnOnce(&ProcessGroup) -> Option<ChildEntry>,
            gate: &crate::process::CommitGate<'_>,
        ) -> io::Result<Self> {
            #[cfg(not(target_os = "macos"))]
            gate(&mut || Ok(()))?;
            let child = tokio::process::Command::from(command).spawn()?;
            let group = ProcessGroup::new(child.id());
            #[cfg(target_os = "macos")]
            let (control, entry) = match launch.handshake_gated(
                child.id().unwrap_or_default(),
                group.stop_flag(),
                || Ok(register(&group)),
                gate,
            ) {
                Ok((control, entry)) => {
                    group.watch_target(control.target());
                    (control, entry)
                }
                Err(failed) => {
                    group.kill_and_release();
                    // A registered launch leaves the ledger only once its
                    // launcher is reaped; otherwise Tokio reaps the dropped child.
                    // Without the launcher's own exec report the target
                    // may have run: the dropped entry stays unconfirmed.
                    if let (Some(Some(entry)), true) = (failed.registered, failed.confirmable) {
                        entry.reap_in_background(child, group.group_wait());
                    }
                    if !failed.confirmable {
                        // The target may have run: the caller must not take this for a launch
                        // that executed nothing.
                        return Err(io::Error::other(crate::owned::LaunchCleanupUnconfirmed(
                            format!(
                                "the launch failed after its commit, and whether its target ran \
                                 is unconfirmed: {}",
                                failed.error
                            ),
                        )));
                    }
                    return Err(failed.error);
                }
            };
            #[cfg(not(target_os = "macos"))]
            let entry = {
                let () = launch;
                register(&group)
            };
            Ok(Self {
                child: Some(child),
                group,
                entry,
                #[cfg(target_os = "macos")]
                control,
                #[cfg(target_os = "macos")]
                finished: None,
            })
        }

        fn note_reaped(&mut self) {
            if let Some(entry) = self.entry.take() {
                entry.reaped();
            }
        }

        pub(crate) fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
            self.child.as_mut().and_then(|child| child.stdin.take())
        }

        pub(crate) fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
            self.child.as_mut().and_then(|child| child.stdout.take())
        }

        pub(crate) fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
            self.child.as_mut().and_then(|child| child.stderr.take())
        }

        pub(crate) fn id(&self) -> Option<u32> {
            self.child.as_ref().and_then(tokio::process::Child::id)
        }

        pub(crate) const fn group(&self) -> &ProcessGroup {
            &self.group
        }

        pub(crate) fn kill(&self) {
            self.group.kill();
        }

        /// The target exited: on macOS its launcher sent the status or was lost;
        /// elsewhere the leader itself exited.
        #[cfg(target_os = "macos")]
        pub(crate) async fn exited(&self) -> io::Result<()> {
            self.control.wait().await;
            Ok(())
        }

        #[cfg(not(target_os = "macos"))]
        pub(crate) async fn exited(&self) -> io::Result<()> {
            self.leader_exited().await
        }

        async fn leader_exited(&self) -> io::Result<()> {
            // Subscribed before the first look, so an exit between the look and
            // the await still wakes it.
            let mut child_signals =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
            loop {
                match self.group.leader() {
                    Some(leader) if !has_exited(leader)? => {
                        child_signals.recv().await;
                    }
                    _ => return Ok(()),
                }
            }
        }

        /// The target's status. On macOS the launcher sent it (or was lost, and
        /// its own status stands in); it stays until its group is killed, which
        /// happens here, before it is reaped.
        #[cfg(target_os = "macos")]
        pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
            use crate::owned::launcher::Outcome;
            if let Some(finished) = &self.finished {
                return finished.clone().map_err(io::Error::other);
            }
            let outcome = self.control.wait().await;
            self.group.kill();
            if outcome
                == (Outcome::Lost {
                    stop_requested: false,
                })
            {
                // Reaped, but the ledger keeps the stop unconfirmed.
                drop(self.entry.take());
            }
            let launcher = self.wait_for_leader().await?;
            let result = crate::owned::launcher::result(outcome, launcher);
            self.finished = Some(
                result
                    .as_ref()
                    .map(|status| *status)
                    .map_err(ToString::to_string),
            );
            result
        }

        #[cfg(not(target_os = "macos"))]
        pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
            self.wait_for_leader().await
        }

        async fn wait_for_leader(&mut self) -> io::Result<ExitStatus> {
            loop {
                self.leader_exited().await?;
                let reaped = match self.group.leader() {
                    Some(leader) => match has_exited(leader) {
                        Ok(true) => {
                            #[cfg(target_os = "macos")]
                            self.confirm_before_reap().await;
                            let child = &mut self.child;
                            self.group.kill_and_reap(|| try_wait(child))?
                        }
                        Ok(false) => None,
                        Err(error) => {
                            self.group.release();
                            return Err(error);
                        }
                    },
                    None => {
                        // Retired without a confirmed empty group (macOS): the entry cannot
                        // leave as reaped.
                        #[cfg(target_os = "macos")]
                        drop(self.entry.take());
                        try_wait(&mut self.child)?
                    }
                };
                if let Some(status) = reaped {
                    self.note_reaped();
                    return Ok(status);
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        pub(crate) fn kill_and_reap_blocking(&mut self) -> io::Result<()> {
            self.kill();
            let Some(leader) = self.group.leader() else {
                // Retired before (an earlier failed wait or reap): nothing confirms this
                // child's reap now, so an entry still held leaves as unconfirmed.
                drop(self.entry.take());
                return Ok(());
            };
            wait_for_exit(leader)?;
            #[cfg(target_os = "macos")]
            if self.entry.is_some() && !self.group.confirm_empty() {
                drop(self.entry.take());
            }
            let child = &mut self.child;
            if self.group.kill_and_reap(|| try_wait(child))?.is_some() {
                self.note_reaped();
            } else {
                drop(self.entry.take());
            }
            Ok(())
        }

        /// Before the exited launcher is reaped, the group is killed and confirmed empty (ADR
        /// 0054 D2); a group that is not confirmed in time lets the ledger entry leave as
        /// unconfirmed, so a restart refuses and a stop reports it.
        #[cfg(target_os = "macos")]
        async fn confirm_before_reap(&mut self) {
            if self.entry.is_none() {
                return;
            }
            // Signalled here, under the leader's lock; the blocking task only observes, so if
            // this future is dropped (a select that a pipe read won) and a later wait retires
            // the child, the abandoned task cannot signal the retired group id.
            let Some(pgid) = self.group.kill_members() else {
                drop(self.entry.take());
                return;
            };
            let wait = self.group.group_wait();
            let confirmed =
                tokio::task::spawn_blocking(move || super::only_leader_left(wait, pgid))
                    .await
                    .unwrap_or(false);
            if !confirmed {
                drop(self.entry.take());
            }
        }

        /// Replaces the group wait of the retirement, so a test can make it fail.
        #[cfg(all(test, target_os = "macos"))]
        pub(crate) fn set_group_wait(&mut self, wait: super::GroupWait) {
            self.group.set_group_wait(wait);
        }

        pub(crate) async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
            self.kill();
            self.wait().await
        }

        /// Kills the group, then confirms that nothing but its exited launcher is left in it
        /// before the launcher is reaped (ADR 0053 D4): the unreaped launcher keeps the group
        /// id reserved, so the listing names this launch's group and no other. Members still
        /// running, or a group that cannot be listed, by `within` leave the launcher unreaped
        /// and the group killed, so the call can be made again.
        ///
        /// # Errors
        /// The group was not confirmed empty, or the launcher's reap failed.
        #[cfg(target_os = "macos")]
        pub(crate) async fn kill_and_confirm_group(
            &mut self,
            within: std::time::Duration,
        ) -> io::Result<ExitStatus> {
            self.kill_and_confirm_group_with(within, crate::group::wait_until_only)
                .await
        }

        /// [`kill_and_confirm_group`](Self::kill_and_confirm_group) with the group's wait given
        /// (a test makes it fail).
        #[cfg(target_os = "macos")]
        pub(crate) async fn kill_and_confirm_group_with(
            &mut self,
            within: std::time::Duration,
            wait_until_only: fn(
                u32,
                &[u32],
                std::time::Instant,
            ) -> Result<(), crate::group::WaitError>,
        ) -> io::Result<ExitStatus> {
            let Some(leader) = self.group.leader() else {
                return self.kill_and_wait().await;
            };
            if self.finished.is_some() {
                return self.wait().await;
            }
            self.kill();
            self.leader_exited().await?;
            let pgid = leader.as_raw_nonzero().get().unsigned_abs();
            let until = std::time::Instant::now() + within;
            tokio::task::spawn_blocking(move || wait_until_only(pgid, &[pgid], until))
                .await
                .map_err(io::Error::other)?
                .map_err(|error| {
                    io::Error::other(format!(
                        "the killed process group {pgid} was not confirmed empty: {error}"
                    ))
                })?;
            self.wait().await
        }
    }

    fn try_wait(child: &mut Option<tokio::process::Child>) -> io::Result<Option<ExitStatus>> {
        child
            .as_mut()
            .map_or(Ok(None), tokio::process::Child::try_wait)
    }

    impl Drop for GroupChild {
        fn drop(&mut self) {
            self.group.kill_and_release();
            if let (Some(entry), Some(child)) = (self.entry.take(), self.child.take()) {
                entry.reap_in_background(
                    child,
                    #[cfg(target_os = "macos")]
                    self.group.group_wait(),
                );
            }
        }
    }
}

/// Pid of a Tokio child that has not been reaped.
#[cfg(not(target_os = "linux"))]
pub(crate) fn unreaped_pid(child: &tokio::process::Child) -> Option<Pid> {
    child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(Pid::from_raw)
}
