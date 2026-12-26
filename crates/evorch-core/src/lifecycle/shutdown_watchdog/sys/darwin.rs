//! aarch64-darwin bounded syscall surface (ADR 0054 D1, "Bounded watchdog"): the same `poll` on
//! the wake socket and the watched descriptor, with the constants of the target's `libc`. The
//! watched descriptor is the watchdog's own kqueue (`EVFILT_SIGNAL`, registered at entry), which
//! stays readable once a shutdown signal was delivered and is never read here, so the watcher
//! observes a signal without consuming it, as it does with the Linux `signalfd`.
//! No logging on the termination path.
use super::{NORMAL_DIAGNOSTIC, PLANNED_DIAGNOSTIC, state::Kind};
use crate::lifecycle::signals::ShutdownInbox;
use std::{
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{fs::FileTypeExt, net::UnixStream},
    },
};

const POLL_ERRORS: libc::c_short = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;

/// The descriptor the watcher polls for a pending signal.
pub(super) trait Watched {
    fn watched_fd(&self) -> RawFd;
}
impl Watched for ShutdownInbox {
    fn watched_fd(&self) -> RawFd {
        self.watched().as_raw_fd()
    }
}
/// Synthetic inboxes of the unit tests.
impl<T: AsRawFd> Watched for T {
    fn watched_fd(&self) -> RawFd {
        self.as_raw_fd()
    }
}

pub(super) fn duplicate(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: fcntl validates the integer and returns exclusive fd ownership.
    let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if new < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(new) })
    }
}
pub(super) fn wake_pair() -> io::Result<(UnixStream, UnixStream)> {
    // std creates the pair with FD_CLOEXEC set right after socketpair (macOS has no
    // SOCK_CLOEXEC); the descriptions are new and exclusive, so their flags change nothing else.
    let (reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    writer.set_nonblocking(true)?;
    for socket in [&reader, &writer] {
        let on: libc::c_int = 1;
        // SAFETY: sets an integer option on an owned socket. macOS has no MSG_NOSIGNAL.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const on).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((reader, writer))
}
pub(super) fn wake(fd: RawFd) {
    let byte = [1u8];
    // SAFETY: owned socket, one nonblocking SIGPIPE-free send (SO_NOSIGPIPE).
    // EAGAIN means unread notifications already make the reader ready.
    unsafe {
        libc::send(fd, byte.as_ptr().cast(), 1, libc::MSG_DONTWAIT);
    }
}
#[cfg(test)]
pub(super) fn pending(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: initialized pollfd; zero timeout, nothing is read.
    unsafe {
        libc::poll(&mut pfd, 1, 0) > 0
            && pfd.revents & libc::POLLIN != 0
            && pfd.revents & POLL_ERRORS == 0
    }
}
pub(super) fn wait(control: RawFd, inbox: Option<RawFd>, timeout: i32) -> (bool, bool) {
    let mut fds = [
        libc::pollfd {
            fd: control,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: inbox.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: initialized array and owned live descriptors.
    let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    if result > 0 && fds[0].revents & libc::POLLIN != 0 {
        let mut bytes = [0u8; 128];
        // SAFETY: nonblocking socket and fixed stack buffer, no retries.
        unsafe {
            libc::read(control, bytes.as_mut_ptr().cast(), bytes.len());
        }
    }
    (
        result > 0 && fds[1].revents & libc::POLLIN != 0 && fds[1].revents & POLL_ERRORS == 0,
        result > 0 && fds[1].revents & POLL_ERRORS != 0,
    )
}
fn block(signals: &[libc::c_int]) -> io::Result<()> {
    // SAFETY: a zeroed sigset_t is valid storage for sigemptyset; changes this thread's mask.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    let error = unsafe {
        libc::sigemptyset(&mut set);
        for &signal in signals {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut())
    };
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error))
    }
}
pub(super) fn prepare_thread_mask() -> io::Result<()> {
    use core_instance::platform::darwin::signals::is_blocked;
    if !is_blocked(libc::SIGINT)? || !is_blocked(libc::SIGTERM)? {
        return Err(io::Error::other(
            "shutdown watchdog requires blocked SIGINT/SIGTERM",
        ));
    }
    // SIGPIPE only in this watchdog thread, retaining INT/TERM. A SIGPIPE raised by a write is
    // directed at the writing thread, so the diagnostic write below cannot end the process.
    block(&[libc::SIGPIPE])
}

#[cfg(test)]
pub(super) fn block_test_signals() -> io::Result<()> {
    block(&[libc::SIGINT, libc::SIGTERM])
}

/// A pipe or socket standard error; a terminal, a file or a closed descriptor gets nothing, as on
/// Linux.
pub(super) enum Diagnostic {
    Stream(OwnedFd),
    None,
}
impl Diagnostic {
    pub(super) fn prepare() -> Self {
        let Ok(copy) = duplicate(2) else {
            return Self::None;
        };
        let file = std::fs::File::from(copy);
        let Ok(metadata) = file.metadata() else {
            return Self::None;
        };
        let kind = metadata.file_type();
        if kind.is_socket() || kind.is_fifo() {
            Self::Stream(file.into())
        } else {
            Self::None
        }
    }
    pub(super) fn terminate(&self, kind: Kind) -> ! {
        // No destructor, error construction, retry, logger, heap or lock: the
        // kind only selects one of two static byte strings.
        let message = match kind {
            Kind::Normal => NORMAL_DIAGNOSTIC,
            Kind::Planned => PLANNED_DIAGNOSTIC,
        };
        unsafe {
            // macOS cannot open a second description of an anonymous pipe (Linux opens
            // /proc/self/fd/2), and `send` with MSG_DONTWAIT still blocks on a full AF_UNIX
            // socket here (measured), so the shared description becomes nonblocking just before
            // the exit: one write below PIPE_BUF either fits whole or fails. SIGPIPE is blocked
            // in this thread.
            if let Self::Stream(fd) = self {
                let raw = fd.as_raw_fd();
                let flags = libc::fcntl(raw, libc::F_GETFL);
                if flags >= 0 && libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0 {
                    libc::write(raw, message.as_ptr().cast(), message.len());
                }
            }
            libc::_exit(74)
        }
    }
}
