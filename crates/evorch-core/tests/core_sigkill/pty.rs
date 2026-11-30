//! Keep PTY hangup out of the owner-death observation.
use super::{observer::PinnedProcess, product::check};
use rustix::process::{Pid, PidfdFlags, PidfdGetfdFlags, pidfd_getfd, pidfd_open};
use std::{
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::MetadataExt,
    },
    path::PathBuf,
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
    let entries = fs::read_dir(format!("/proc/{}/fdinfo", owner.identity.pid))?;
    let found = find_master(
        entries.map(|entry| entry.map(|e| e.path())),
        &slave,
        |number| pidfd_getfd(&pidfd, number, PidfdGetfdFlags::empty()).map_err(Into::into),
    )?;
    check(
        owner.unchanged() && target.unchanged(),
        "PTY owners changed during master capture",
    )?;
    found.ok_or_else(|| io::Error::other("core has no master for target's PTY"))
}

fn find_master(
    paths: impl IntoIterator<Item = io::Result<PathBuf>>,
    slave: &fs::Metadata,
    mut duplicate: impl FnMut(RawFd) -> io::Result<OwnedFd>,
) -> io::Result<Option<OwnedFd>> {
    for path in paths {
        let path = path?;
        let info = match fs::read_to_string(&path) {
            Ok(info) => info,
            // Unrelated core descriptors may close while we inspect them.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !info.lines().any(|line| line.starts_with("tty-index:")) {
            continue;
        }
        let number = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .parse()
            .map_err(io::Error::other)?;
        let master = match duplicate(number) {
            Ok(master) => master,
            // fdinfo was read before the owner closed the candidate.
            Err(error) if error.raw_os_error() == Some(libc::EBADF) => continue,
            Err(error) => return Err(error),
        };
        // Authenticate the slave using the duplicated master, not a pathname
        // or a guessed global PTY index (devpts namespaces can reuse indices).
        let peer = match open_peer(&master) {
            Ok(peer) => peer,
            // The number may now identify a non-PTY file.
            Err(error) if error.raw_os_error() == Some(libc::ENOTTY) => continue,
            Err(error) => return Err(error),
        };
        let actual = peer.metadata()?;
        if (actual.dev(), actual.ino(), actual.rdev()) == (slave.dev(), slave.ino(), slave.rdev()) {
            return Ok(Some(master));
        }
    }
    Ok(None)
}

fn open_peer(master: &OwnedFd) -> io::Result<fs::File> {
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
    Ok(fs::File::from(unsafe { OwnedFd::from_raw_fd(peer) }))
}

pub fn fd_scan_control(reuse: bool) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let open_master = || {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open("/dev/ptmx")
            .map(OwnedFd::from)
    };
    let mut stale = Some(open_master()?);
    let wanted = open_master()?;
    if unsafe { libc::unlockpt(wanted.as_raw_fd()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let slave = open_peer(&wanted)?;
    let replacement = fs::File::open("/dev/null")?;
    let stale_fd = stale.as_ref().unwrap().as_raw_fd();
    let paths = [stale_fd, wanted.as_raw_fd()]
        .map(|fd| Ok(PathBuf::from(format!("/proc/self/fdinfo/{fd}"))));
    let slave = slave.metadata()?;
    let mut changed = false;
    let result = find_master(paths, &slave, |fd| {
        // The scan has read the actual tty-index, but has yet to duplicate.
        if fd == stale_fd {
            changed = true;
            if reuse {
                rustix::io::dup2(&replacement, stale.as_mut().unwrap())?;
            } else {
                drop(stale.take());
            }
        }
        // This control is single-threaded: the closed number cannot be
        // reallocated by another thread before this fcntl.
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(dup) })
    })?
    .ok_or_else(|| io::Error::other("did not scan past the changed PTY candidate"))?;
    check(
        changed && open_peer(&result)?.metadata()?.ino() == slave.ino(),
        "did not retain the matching PTY after the candidate changed",
    )
}
