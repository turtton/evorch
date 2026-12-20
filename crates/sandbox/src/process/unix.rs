use std::io;
use std::os::unix::process::CommandExt;
#[cfg(not(target_os = "linux"))]
use std::process::Command;

use std::sync::{Arc, Mutex, PoisonError};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};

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
        }
    }

    /// The group (and leader) id, until the leader is reaped.
    pub fn leader(&self) -> Option<Pid> {
        *self.lock()
    }

    /// Send SIGKILL to the whole group, unless its leader has been reaped.
    pub fn kill(&self) {
        if let Some(leader) = *self.lock() {
            let _ = rustix::process::kill_process_group(leader, Signal::KILL);
        }
    }

    /// Send SIGTERM to the whole group while the leader still reserves its id.
    pub fn terminate(&self) {
        if let Some(leader) = *self.lock() {
            let _ = rustix::process::kill_process_group(leader, Signal::TERM);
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
            let _ = rustix::process::kill_process_group(pid, Signal::KILL);
        }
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
            let _ = rustix::process::kill_process_group(pid, Signal::KILL);
        }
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

/// Pid of a Tokio child that has not been reaped.
#[cfg(not(target_os = "linux"))]
pub(crate) fn unreaped_pid(child: &tokio::process::Child) -> Option<Pid> {
    child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(Pid::from_raw)
}
