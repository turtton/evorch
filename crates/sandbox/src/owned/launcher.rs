//! The macOS launcher between an owner and its target (ADR 0052, step 5).
//!
//! Every non-PTY launch of the macOS owner adapter goes through it. The process
//! the owner starts is the launcher: after the standard library forked it and
//! set up its standard streams, the launcher runs in the pre-exec hook and never
//! returns from it. It is the leader of the new session and group, and:
//!
//! 1. closes every descriptor but its standard streams and its end of the
//!    control channel, a socket pair whose other end only the owner holds;
//! 2. reports its pid and waits; the owner registers the group in the ledger and
//!    then acknowledges. Without the acknowledgement (registration failed, the
//!    owner is gone) it exits and nothing is executed;
//! 3. forks the target, in the same group with only the standard streams, and
//!    reports whether it was executed, or the error of executing it, which the
//!    owner returns as the launch error; the launcher itself keeps no standard
//!    stream, so a reader sees end-of-file once the target's side is gone;
//! 4. while the target runs, end-of-file on the control channel (the owner is
//!    gone) kills the whole group;
//! 5. once the target exited it reaps it, sends its status and keeps running,
//!    so the group id stays reserved, until end-of-file kills the group;
//! 6. the owner kills what is left of the group and reaps the launcher. The
//!    status received in step 5 is the result; the launcher's own is not used.
//!
//! The launcher ignores `SIGPIPE`, so an owner that died during the send counts
//! as owner loss, and the stop signals (`SIGINT`, `SIGTERM`, `SIGHUP`,
//! `SIGQUIT`), so that a group-wide terminate reaches the target and the
//! launcher stays to report how it ended. The target gets the default actions
//! back. The launcher was forked from a multi-threaded owner, so between fork
//! and exit it makes only system calls on memory prepared before the fork.

use std::{
    collections::BTreeMap,
    ffi::{CString, OsString},
    io::{self, Read as _, Write as _},
    mem::size_of,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt as _, process::ExitStatusExt as _},
    },
    process::{Command, ExitStatus},
    sync::{Mutex, PoisonError},
};

use libc::c_int;

const READY: u8 = b'R';
const ACK: u8 = b'A';
const EXECUTED: u8 = b'X';
const EXEC_FAILED: u8 = b'E';
const STATUS: u8 = b'S';
/// A message of the launcher: its tag and four little-endian bytes.
const MESSAGE: usize = 5;
/// The launcher's own exit status when it stops before executing anything.
/// The owner never reads it as a result.
const LAUNCHER_FAILED: c_int = 125;

const STOP_SIGNALS: [c_int; 5] = [
    libc::SIGPIPE,
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGQUIT,
];

/// A failure injected into the launcher for the lifetime tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    None,
    #[cfg_attr(not(test), allow(dead_code))]
    ExitBeforeReady,
}

/// A launch whose process is not started yet: the owner's end of the control
/// channel and the launcher's end, which the owner closes once it started.
#[derive(Debug)]
pub(crate) struct Pending {
    owner: UnixStream,
    launcher: OwnedFd,
}

/// Makes `command` start as a launcher. Call after every other pre-exec hook
/// (the new session first), then spawn it and call [`Pending::handshake`].
/// The target is executed by the launcher with `command`'s program, arguments
/// and environment: the inherited one when `inherit_env`, with its changes.
///
/// # Errors
/// The error of creating the control channel, or a NUL in the target.
pub(crate) fn prepare(command: &mut Command, inherit_env: bool) -> io::Result<Pending> {
    prepare_with(command, inherit_env, Fault::None)
}

pub(crate) fn prepare_with(
    command: &mut Command,
    inherit_env: bool,
    fault: Fault,
) -> io::Result<Pending> {
    let target = Target::of(command, inherit_env)?;
    let (owner, launcher) = UnixStream::pair()?;
    // Above the standard streams, which the child's stdio setup replaces
    // before the hook runs. Close-on-exec, so no other child keeps it.
    let launcher = dup_above_standard_streams(&launcher)?;
    let control = launcher.as_raw_fd();
    let mut listing = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        listing_capacity()
    ];
    // SAFETY: the hook runs in the forked child. It allocates nothing and
    // makes only system calls on the listing and stack buffers it owns.
    unsafe {
        command.pre_exec(move || run(control, &mut listing, &target, fault));
    }
    Ok(Pending { owner, launcher })
}

/// What the target executes, built before the fork: `execvp` arguments and the
/// environment it is executed with, each as NUL-terminated pointer arrays.
struct Target {
    _strings: Vec<CString>,
    program: *const libc::c_char,
    argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
}

// SAFETY: the pointers point into `_strings`, which the target owns and never
// changes; they are only read, in the forked child.
unsafe impl Send for Target {}
// SAFETY: as for `Send`; nothing is written through a shared reference.
unsafe impl Sync for Target {}

impl Target {
    fn of(command: &Command, inherit_env: bool) -> io::Result<Self> {
        use std::os::unix::ffi::OsStrExt as _;
        let mut env: BTreeMap<OsString, OsString> = if inherit_env {
            std::env::vars_os().collect()
        } else {
            BTreeMap::new()
        };
        for (key, value) in command.get_envs() {
            match value {
                Some(value) => env.insert(key.to_owned(), value.to_owned()),
                None => env.remove(key),
            };
        }
        let text = |bytes: &[u8]| {
            CString::new(bytes).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "nul byte found in provided data",
                )
            })
        };
        let argv = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| text(arg.as_bytes()))
            .collect::<io::Result<Vec<_>>>()?;
        let envp = env
            .iter()
            .map(|(key, value)| text(&[key.as_bytes(), b"=", value.as_bytes()].concat()))
            .collect::<io::Result<Vec<_>>>()?;
        let pointers = |strings: &[CString]| {
            strings
                .iter()
                .map(|string| string.as_ptr())
                .chain(std::iter::once(std::ptr::null()))
                .collect::<Vec<_>>()
        };
        let (argv_pointers, envp_pointers) = (pointers(&argv), pointers(&envp));
        let program = argv_pointers[0];
        let mut strings = argv;
        strings.extend(envp);
        Ok(Self {
            _strings: strings,
            program,
            argv: argv_pointers,
            envp: envp_pointers,
        })
    }
}

fn dup_above_standard_streams(fd: &UnixStream) -> io::Result<OwnedFd> {
    // SAFETY: duplicates a descriptor this function borrows; the new one is owned.
    let raw = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Room for every descriptor the owner holds now, twice over: the launcher
/// lists its descriptors into it without allocating, and closes them all one by
/// one up to the descriptor limit when the list does not fit.
fn listing_capacity() -> usize {
    // SAFETY: a size query with no buffer.
    let bytes = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            std::ptr::null_mut(),
            0,
        )
    };
    usize::try_from(bytes).unwrap_or(0) / size_of::<libc::proc_fdinfo>() * 2 + 64
}

impl Pending {
    /// Waits for the started launcher's ready report, runs `register` and
    /// acknowledges, after which the launcher starts the target. When the
    /// launcher stops before it is ready, or `register` fails, the owner's end
    /// is dropped without an acknowledgement and the launcher exits without
    /// executing anything; the caller still kills and reaps it.
    ///
    /// # Errors
    /// The launcher stopped or misbehaved before it was ready, the error of
    /// `register`, or the acknowledgement could not be sent.
    pub(crate) fn handshake<R>(
        self,
        leader: u32,
        register: impl FnOnce() -> io::Result<R>,
    ) -> io::Result<(Control, R)> {
        let Self {
            mut owner,
            launcher,
        } = self;
        drop(launcher);
        let mut ready = [0; MESSAGE];
        owner.read_exact(&mut ready).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("the launcher stopped before it was ready: {error}"),
            )
        })?;
        if ready[0] != READY || payload(&ready) != leader.to_le_bytes() {
            return Err(io::Error::other(
                "the launcher sent an unexpected ready report",
            ));
        }
        let registered = register()?;
        owner.write_all(&[ACK])?;
        let mut executed = [0; MESSAGE];
        owner.read_exact(&mut executed).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("the launcher stopped before the target was executed: {error}"),
            )
        })?;
        match executed[0] {
            EXECUTED => {}
            EXEC_FAILED => {
                return Err(io::Error::from_raw_os_error(i32::from_le_bytes(payload(
                    &executed,
                ))));
            }
            _ => {
                return Err(io::Error::other(
                    "the launcher sent an unexpected execution report",
                ));
            }
        }
        owner.set_nonblocking(true)?;
        Ok((
            Control {
                stream: owner,
                outcome: Mutex::new(None),
            },
            registered,
        ))
    }
}

fn payload(message: &[u8; MESSAGE]) -> [u8; 4] {
    [message[1], message[2], message[3], message[4]]
}

/// How the target of an acknowledged launch ended, as the owner learnt it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The launcher reaped the target and sent this status.
    Exited(ExitStatus),
    /// The control channel ended without a status: the launcher was killed
    /// (the owner's own kill included) or failed.
    Lost,
}

/// The run's result once the launcher was reaped. The target's status when the
/// launcher sent it; when the owner stopped the group itself, the launcher's
/// own (killed) status. A launcher lost without a stop request is an error:
/// like a lost guard on Linux, its stop is unconfirmed.
///
/// # Errors
/// The launcher was lost although nobody asked the group to stop.
pub(crate) fn result(
    outcome: Outcome,
    stopped: bool,
    launcher: ExitStatus,
) -> io::Result<ExitStatus> {
    match outcome {
        Outcome::Exited(status) => Ok(status),
        Outcome::Lost if stopped => Ok(launcher),
        Outcome::Lost => Err(io::Error::other(format!(
            "the launcher was lost before it reported the target's status ({launcher}); \
             the stop of its group is unconfirmed"
        ))),
    }
}

/// The owner's end of an acknowledged launch.
#[derive(Debug)]
pub(crate) struct Control {
    stream: UnixStream,
    outcome: Mutex<Option<Outcome>>,
}

impl Control {
    /// The outcome, once the launcher sent it or the channel ended. Never blocks.
    pub(crate) fn poll(&self) -> Option<Outcome> {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        if outcome.is_none() {
            *outcome = self.receive();
        }
        *outcome
    }

    /// Reads the status message once it is whole. The message is peeked
    /// first, so a partial one stays in the socket.
    fn receive(&self) -> Option<Outcome> {
        let mut message = [0; MESSAGE];
        loop {
            // SAFETY: receives into a stack buffer of the length passed.
            let peeked = unsafe {
                libc::recv(
                    self.stream.as_raw_fd(),
                    message.as_mut_ptr().cast(),
                    MESSAGE,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            match peeked {
                0 => return Some(Outcome::Lost),
                n if n < 0 => match io::Error::last_os_error().kind() {
                    io::ErrorKind::Interrupted => {}
                    io::ErrorKind::WouldBlock => return None,
                    _ => return Some(Outcome::Lost),
                },
                n if (n as usize) < MESSAGE => return None,
                _ => break,
            }
        }
        if (&self.stream).read_exact(&mut message).is_err() || message[0] != STATUS {
            return Some(Outcome::Lost);
        }
        Some(Outcome::Exited(ExitStatus::from_raw(i32::from_le_bytes(
            payload(&message),
        ))))
    }

    /// Blocks until [`poll`](Self::poll) has an outcome.
    pub(crate) fn wait_blocking(&self) -> Outcome {
        loop {
            if let Some(outcome) = self.poll() {
                return outcome;
            }
            let mut fd = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: polls one descriptor this control owns.
            if unsafe { libc::poll(&mut fd, 1, -1) } < 0
                && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
            {
                return self.lost();
            }
        }
    }

    /// Waits on the runtime's reactor until [`poll`](Self::poll) has an outcome.
    pub(crate) async fn wait(&self) -> Outcome {
        loop {
            if let Some(outcome) = self.poll() {
                return outcome;
            }
            let readable = tokio::io::unix::AsyncFd::with_interest(
                Borrowed(self.stream.as_raw_fd()),
                tokio::io::Interest::READABLE,
            );
            let Ok(readable) = readable else {
                return self.lost();
            };
            if readable.readable().await.is_err() {
                return self.lost();
            }
        }
    }

    /// The channel can no longer be read: the target is treated as lost.
    fn lost(&self) -> Outcome {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        *outcome.get_or_insert(Outcome::Lost)
    }
}

/// A descriptor the control owns, registered with the reactor for one wait.
struct Borrowed(RawFd);

impl AsRawFd for Borrowed {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

/// The launcher, in the forked child. Never returns: the target is executed
/// here, and the launcher exits.
fn run(
    control: RawFd,
    listing: &mut [libc::proc_fdinfo],
    target: &Target,
    fault: Fault,
) -> io::Result<()> {
    // SAFETY: async-signal-safe system calls on descriptors and buffers this
    // process owns; nothing is allocated.
    unsafe {
        for signal in STOP_SIGNALS {
            libc::signal(signal, libc::SIG_IGN);
        }
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        close_other_descriptors(control, listing);
        if fault == Fault::ExitBeforeReady {
            libc::_exit(LAUNCHER_FAILED);
        }
        if !send(control, READY, libc::getpid()) {
            libc::_exit(LAUNCHER_FAILED);
        }
        let mut ack = [0];
        if read_byte(control, &mut ack) != 1 || ack[0] != ACK {
            libc::_exit(LAUNCHER_FAILED);
        }
        let queue = libc::kqueue();
        if queue < 0 {
            libc::_exit(LAUNCHER_FAILED);
        }
        // Registered before the fork, so the target's exit cannot be missed.
        let changes = [
            event(control as usize, libc::EVFILT_READ),
            event(libc::SIGCHLD as usize, libc::EVFILT_SIGNAL),
        ];
        if libc::kevent(
            queue,
            changes.as_ptr(),
            changes.len() as c_int,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        ) < 0
        {
            libc::_exit(LAUNCHER_FAILED);
        }
        // Closed by a successful exec; carries the error of a failed one.
        let mut report = [0; 2];
        if libc::pipe(report.as_mut_ptr()) < 0
            || libc::fcntl(report[1], libc::F_SETFD, libc::FD_CLOEXEC) < 0
        {
            libc::_exit(LAUNCHER_FAILED);
        }
        match libc::fork() {
            0 => execute(target, [control, queue, report[0]], report[1]),
            child if child > 0 => {
                libc::close(report[1]);
                for stream in 0..=2 {
                    libc::close(stream);
                }
                let mut error = [0; 4];
                let read = read_full(report[0], &mut error);
                libc::close(report[0]);
                let reported = match read {
                    0 => send(control, EXECUTED, 0),
                    4 => send(control, EXEC_FAILED, i32::from_le_bytes(error)),
                    _ => false,
                };
                if !reported {
                    libc::kill(0, libc::SIGKILL);
                    libc::_exit(LAUNCHER_FAILED);
                }
                supervise(control, queue, child)
            }
            _ => libc::_exit(LAUNCHER_FAILED),
        }
    }
}

/// The target, in the launcher's forked child: restores the stop signals,
/// closes the launcher's descriptors and executes. On failure the error goes
/// to `report` and the target exits 127, as a shell reports it.
unsafe fn execute(target: &Target, launcher: [RawFd; 3], report: RawFd) -> ! {
    // SAFETY: async-signal-safe calls in the single-threaded child; the target's
    // pointers were built before the fork and stay valid.
    unsafe {
        for signal in STOP_SIGNALS {
            libc::signal(signal, libc::SIG_DFL);
        }
        for fd in launcher {
            libc::close(fd);
        }
        *libc::_NSGetEnviron() = target.envp.as_ptr().cast_mut().cast();
        libc::execvp(target.program, target.argv.as_ptr());
        let error = errno().to_le_bytes();
        write_all(report, &error);
        libc::_exit(127)
    }
}

/// Steps 4 and 5: reports the target's status once, and kills the group on
/// end-of-file or any failure of the control channel.
unsafe fn supervise(control: RawFd, queue: c_int, target: libc::pid_t) -> ! {
    let stop = || -> ! {
        // SAFETY: signals this process's own group, itself included.
        unsafe {
            libc::kill(0, libc::SIGKILL);
            libc::_exit(LAUNCHER_FAILED)
        }
    };
    let mut reported = false;
    loop {
        if !reported {
            let mut status = 0;
            // SAFETY: waits for this process's own child without blocking.
            match unsafe { libc::waitpid(target, &mut status, libc::WNOHANG) } {
                0 => {}
                reaped if reaped == target => {
                    if !send(control, STATUS, status) {
                        stop();
                    }
                    reported = true;
                }
                _ if errno() == libc::EINTR => continue,
                _ => stop(),
            }
        }
        // SAFETY: a zeroed kevent is a valid output buffer.
        let mut fired: libc::kevent = unsafe { std::mem::zeroed() };
        // SAFETY: waits on this process's own queue into one stack event.
        let count =
            unsafe { libc::kevent(queue, std::ptr::null(), 0, &mut fired, 1, std::ptr::null()) };
        if count < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            stop();
        }
        if count == 1 && fired.filter == libc::EVFILT_READ {
            let mut byte = [0];
            match read_byte(control, &mut byte) {
                0 => stop(),
                n if n < 0 && errno() != libc::EINTR && errno() != libc::EAGAIN => stop(),
                _ => {}
            }
        }
    }
}

fn event(ident: usize, filter: i16) -> libc::kevent {
    libc::kevent {
        ident,
        filter,
        flags: libc::EV_ADD,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}

/// Closes every descriptor except the standard streams and `control`, from the
/// kernel's list of this process's descriptors, or one by one up to the
/// descriptor limit when the list did not fit.
unsafe fn close_other_descriptors(control: RawFd, listing: &mut [libc::proc_fdinfo]) {
    let size = c_int::try_from(std::mem::size_of_val(listing)).unwrap_or(c_int::MAX);
    // SAFETY: lists into a buffer of `size` bytes this process owns.
    let bytes = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            listing.as_mut_ptr().cast(),
            size,
        )
    };
    let keep = |fd: RawFd| fd <= 2 || fd == control;
    if bytes > 0 && bytes < size {
        let count = bytes as usize / size_of::<libc::proc_fdinfo>();
        for info in &listing[..count] {
            if !keep(info.proc_fd) {
                // SAFETY: closes a descriptor of this process.
                unsafe { libc::close(info.proc_fd) };
            }
        }
    } else {
        // SAFETY: reads this process's descriptor limit.
        let limit = unsafe { libc::getdtablesize() };
        for fd in 3..limit {
            if !keep(fd) {
                // SAFETY: closes a descriptor of this process, if open.
                unsafe { libc::close(fd) };
            }
        }
    }
}

fn send(fd: RawFd, tag: u8, value: i32) -> bool {
    let value = value.to_le_bytes();
    write_all(fd, &[tag, value[0], value[1], value[2], value[3]])
}

/// Reads until `buffer` is full or end-of-file; the count, or -1 on an error.
fn read_full(fd: RawFd, buffer: &mut [u8]) -> isize {
    let mut filled = 0;
    while filled < buffer.len() {
        // SAFETY: reads into the unfilled rest of the buffer.
        let read = unsafe {
            libc::read(
                fd,
                buffer[filled..].as_mut_ptr().cast(),
                buffer.len() - filled,
            )
        };
        match read {
            0 => break,
            n if n > 0 => filled += n as usize,
            _ if errno() == libc::EINTR => {}
            _ => return -1,
        }
    }
    filled as isize
}

fn write_all(fd: RawFd, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        // SAFETY: writes from a buffer of the length passed.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written > 0 {
            bytes = &bytes[written as usize..];
        } else if written < 0 && errno() == libc::EINTR {
            continue;
        } else {
            return false;
        }
    }
    true
}

fn read_byte(fd: RawFd, byte: &mut [u8; 1]) -> isize {
    loop {
        // SAFETY: reads into a one-byte buffer.
        let read = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
        if read < 0 && errno() == libc::EINTR {
            continue;
        }
        return read;
    }
}

fn errno() -> c_int {
    // SAFETY: the calling thread's errno.
    unsafe { *libc::__error() }
}

#[cfg(test)]
mod tests;
