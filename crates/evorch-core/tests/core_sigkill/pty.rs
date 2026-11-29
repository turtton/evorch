//! Keep PTY hangup out of the owner-death observation.
use super::{observer::PinnedProcess, product::check};
use rustix::process::{Pid, PidfdFlags, PidfdGetfdFlags, pidfd_getfd, pidfd_open};
use std::{
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
};

/// Duplicate the core's master for the target's actual stdin slave. Opening
/// /proc/<core>/fd/<n> would allocate a *new* PTY, not duplicate this one.
///
/// The caller holds this until pidfd death AND strace closure/reap evidence.
/// Otherwise core SIGKILL closes the last master: the kernel sends HUP/CONT to
/// the guard, which forwards HUP to bwrap while also KILLing it. strace can race
/// that signal-delivery stop with death (GETSIGINFO ESRCH -> LISTEN EIO), detach
/// every tracee and lose the guard's final wait4 even though it did reap.
pub fn hold_master(owner: &PinnedProcess, target: &PinnedProcess) -> io::Result<OwnedFd> {
    check(
        owner.unchanged() && target.unchanged(),
        "PTY owners changed",
    )?;
    let pidfd = pidfd_open(
        Pid::from_raw(owner.identity.pid).unwrap(),
        PidfdFlags::empty(),
    )?;
    let slave = fs::metadata(format!("/proc/{}/fd/0", target.identity.pid))?;
    let mut found = None;
    for entry in fs::read_dir(format!("/proc/{}/fdinfo", owner.identity.pid))? {
        let entry = entry?;
        let info = match fs::read_to_string(entry.path()) {
            Ok(info) => info,
            // Unrelated core descriptors may close while we inspect them.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !info.lines().any(|line| line.starts_with("tty-index:")) {
            continue;
        }
        let number = entry
            .file_name()
            .to_string_lossy()
            .parse()
            .map_err(io::Error::other)?;
        let master = pidfd_getfd(&pidfd, number, PidfdGetfdFlags::empty())?;
        // Authenticate the slave using the duplicated master, not a pathname
        // or a guessed global PTY index (devpts namespaces can reuse indices).
        let peer = unsafe {
            libc::ioctl(
                master.as_raw_fd(),
                libc::TIOCGPTPEER,
                libc::O_RDONLY | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if peer < 0 {
            return Err(io::Error::last_os_error());
        }
        let peer = fs::File::from(unsafe { OwnedFd::from_raw_fd(peer) });
        let actual = peer.metadata()?;
        if (actual.dev(), actual.ino(), actual.rdev()) == (slave.dev(), slave.ino(), slave.rdev()) {
            found = Some(master);
            break;
        }
    }
    check(
        owner.unchanged() && target.unchanged(),
        "PTY owners changed during master capture",
    )?;
    found.ok_or_else(|| io::Error::other("core has no master for target's PTY"))
}
