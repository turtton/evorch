//! The macOS launcher between an owner and its target (ADR 0052, step 5).
//!
//! Every non-PTY launch of the macOS owner adapter goes through it. The owner
//! executes its own binary again as the launcher: the standard library forks,
//! sets up the standard streams, the directory and the environment of the
//! target, and executes the current executable with a marker argument, the
//! control descriptor and the target's program and arguments. In the new image
//! an initializer (`__mod_init_func`) recognises the marker before `main` and
//! runs the launcher; anything else continues to `main` untouched.
//!
//! A re-exec rather than a separate launcher binary: every binary that links
//! the launch path (the core, the CLI, test harnesses) carries the launcher, so
//! there is nothing to install, sign or locate beside it. The launcher is a
//! fresh, single-threaded image, and it starts the target with `posix_spawnp`,
//! which the kernel performs without running any `pthread_atfork` handler; the
//! target's arguments and environment are the ones the image was executed with.
//!
//! States, as in the ADR:
//!
//! 1. it closes every descriptor but its standard streams and its end of the
//!    control channel, a socket pair whose other end only the owner holds;
//! 2. it reports its pid and waits; the owner registers the group in the ledger
//!    and then acknowledges. Without the acknowledgement (registration failed,
//!    the owner is gone) it exits and nothing is executed;
//! 3. it spawns the target in its group with only the standard streams and
//!    reports that it was executed, or the error of executing it, which the
//!    owner returns as the launch error. It keeps no standard stream, so a
//!    reader sees end-of-file once the target's side is gone;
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
//! back.

use std::{
    ffi::{CStr, OsStr},
    io::{self, Read as _, Write as _},
    mem::size_of,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            ffi::OsStrExt as _, net::UnixStream, process::CommandExt as _,
            process::ExitStatusExt as _,
        },
    },
    path::PathBuf,
    process::{Command, ExitStatus},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use libc::{c_char, c_int};

use super::OwnedCommand;

/// The first argument of an image executed as the launcher.
const MARKER: &CStr = c"--evorch-sandbox-launcher";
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

/// A failure injected into the launcher for the lifetime tests, passed to it
/// as its second argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    None,
    #[cfg_attr(not(test), allow(dead_code))]
    ExitBeforeReady,
}

impl Fault {
    const NONE: &CStr = c"run";
    const EXIT_BEFORE_READY: &CStr = c"exit-before-ready";

    fn argument(self) -> &'static CStr {
        match self {
            Self::None => Self::NONE,
            Self::ExitBeforeReady => Self::EXIT_BEFORE_READY,
        }
    }
}

/// The initializer every image linking this module runs before `main`. It
/// returns at once unless the image was executed as a launcher. Nothing may
/// refer to it: the linker turns the section into `__init_offsets` and gives
/// the static no address. `#[used]` keeps it, and rustc's `symbols.o` keeps
/// the object holding it in every image that links this crate.
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func,mod_init_funcs")]
static LAUNCHER_ENTRY: extern "C" fn(c_int, *const *const c_char, *const *const c_char) = entry;

/// A launch whose process is not started yet: the owner's end of the control
/// channel and the launcher's end, which the owner closes once it started.
#[derive(Debug)]
pub(crate) struct Pending {
    owner: UnixStream,
    launcher: OwnedFd,
}

/// The command that starts `command` through the launcher, under the launch
/// policy (a new session, the stop signals unblocked). Spawn it, then call
/// [`Pending::handshake`].
///
/// # Errors
/// The current executable cannot be found, the control channel cannot be
/// created, or the target holds a NUL.
pub(crate) fn prepare(command: &mut OwnedCommand) -> io::Result<(Command, Pending)> {
    prepare_with(command, Fault::None)
}

pub(crate) fn prepare_with(
    command: &mut OwnedCommand,
    fault: Fault,
) -> io::Result<(Command, Pending)> {
    let (owner, launcher) = UnixStream::pair()?;
    // Above the standard streams, which the child's stdio setup replaces.
    // Close-on-exec, so no other child keeps it; only this launch's child
    // clears the flag on its own copy.
    let launcher = dup_above_standard_streams(&launcher)?;
    let control = launcher.as_raw_fd();
    let control_argument = control.to_string();
    let mut raw = command.raw_through(
        launcher_executable()?,
        &[
            OsStr::new(MARKER.to_str().expect("ASCII")),
            OsStr::new(fault.argument().to_str().expect("ASCII")),
            OsStr::new(&control_argument),
        ],
    )?;
    crate::process::apply_launch_policy(&mut raw);
    // SAFETY: one async-signal-safe call on a descriptor of the forked child.
    unsafe {
        raw.pre_exec(move || {
            if libc::fcntl(control, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((raw, Pending { owner, launcher }))
}

/// This process's executable, found once.
/// The arguments a launch puts before the target's argv, at their largest
/// (the longest fault, the widest descriptor), for sizing the launcher's
/// `execve` against `ARG_MAX`.
///
/// # Errors
/// The current executable cannot be found.
pub(crate) fn exec_prefix() -> io::Result<Vec<std::ffi::OsString>> {
    let widest_fault = [Fault::NONE, Fault::EXIT_BEFORE_READY]
        .into_iter()
        .max_by_key(|fault| fault.to_bytes().len())
        .unwrap_or(Fault::NONE);
    Ok(vec![
        launcher_executable()?.as_os_str().to_owned(),
        OsStr::from_bytes(MARKER.to_bytes()).to_owned(),
        OsStr::from_bytes(widest_fault.to_bytes()).to_owned(),
        libc::c_int::MAX.to_string().into(),
    ])
}

fn launcher_executable() -> io::Result<&'static std::path::Path> {
    static EXECUTABLE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    EXECUTABLE
        .get_or_init(|| std::env::current_exe().map_err(|error| error.to_string()))
        .as_deref()
        .map_err(|error| {
            io::Error::other(format!(
                "the launcher (this executable) cannot be found: {error}"
            ))
        })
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

/// A launch that failed after the launcher started, with what was registered
/// for it: the caller kills and reaps the launcher and only then confirms the
/// registration, so a failed launch never leaves the ledger unconfirmed.
#[derive(Debug)]
pub(crate) struct Failed<R> {
    pub(crate) error: io::Error,
    pub(crate) registered: Option<R>,
}

impl Pending {
    /// Waits for the started launcher's ready report, runs `register` and
    /// acknowledges, then waits for the report that the target was executed.
    /// When the launcher stops before it is ready, or `register` fails, the
    /// owner's end is dropped without an acknowledgement and the launcher exits
    /// without executing anything. `stop` is the group's stop-request flag,
    /// which a lost launcher is judged by.
    ///
    /// # Errors
    /// The launcher stopped or misbehaved before the target was executed, the
    /// error of `register`, or the error of executing the target. The caller
    /// still kills and reaps the launcher.
    pub(crate) fn handshake<R>(
        self,
        leader: u32,
        stop: Arc<AtomicBool>,
        register: impl FnOnce() -> io::Result<R>,
    ) -> Result<(Control, R), Failed<R>> {
        let Self {
            mut owner,
            launcher,
        } = self;
        drop(launcher);
        let failed = |error| Failed {
            error,
            registered: None,
        };
        let mut ready = [0; MESSAGE];
        owner.read_exact(&mut ready).map_err(|error| {
            failed(io::Error::new(
                error.kind(),
                format!("the launcher stopped before it was ready: {error}"),
            ))
        })?;
        if ready[0] != READY || payload(&ready) != leader.to_le_bytes() {
            return Err(failed(io::Error::other(
                "the launcher sent an unexpected ready report",
            )));
        }
        let registered = register().map_err(failed)?;
        match acknowledge(&mut owner) {
            Ok(()) => Ok((Control::new(owner, stop), registered)),
            Err(error) => Err(Failed {
                error,
                registered: Some(registered),
            }),
        }
    }
}

/// Step 2's acknowledgement and step 3's report.
fn acknowledge(owner: &mut UnixStream) -> io::Result<()> {
    owner.write_all(&[ACK])?;
    let mut executed = [0; MESSAGE];
    owner.read_exact(&mut executed).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("the launcher stopped before the target was executed: {error}"),
        )
    })?;
    match executed[0] {
        EXECUTED => owner.set_nonblocking(true),
        EXEC_FAILED => Err(io::Error::from_raw_os_error(i32::from_le_bytes(payload(
            &executed,
        )))),
        _ => Err(io::Error::other(
            "the launcher sent an unexpected execution report",
        )),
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
    /// The control channel ended without a status: the launcher was killed or
    /// failed. Whether an owner had asked the group to stop is latched when
    /// the loss is first observed, so a later stop cannot excuse it.
    Lost { stop_requested: bool },
}

/// The run's result once the launcher was reaped. The target's status when the
/// launcher sent it; when the owner stopped the group itself, the launcher's
/// own (killed) status. A launcher lost without a stop request is an error:
/// like a lost guard on Linux, its stop is unconfirmed.
///
/// # Errors
/// The launcher was lost although nobody asked the group to stop.
pub(crate) fn result(outcome: Outcome, launcher: ExitStatus) -> io::Result<ExitStatus> {
    match outcome {
        Outcome::Exited(status) => Ok(status),
        Outcome::Lost {
            stop_requested: true,
        } => Ok(launcher),
        Outcome::Lost {
            stop_requested: false,
        } => Err(unconfirmed(launcher)),
    }
}

pub(crate) fn unconfirmed(launcher: ExitStatus) -> io::Error {
    io::Error::other(format!(
        "the launcher was lost before it reported the target's status ({launcher}); \
         the stop of its group is unconfirmed"
    ))
}

/// The owner's end of an acknowledged launch.
#[derive(Debug)]
pub(crate) struct Control {
    stream: UnixStream,
    stop: Arc<AtomicBool>,
    state: Mutex<Received>,
}

/// What has arrived of the status message, and the outcome once known.
#[derive(Debug, Default)]
struct Received {
    message: [u8; MESSAGE],
    filled: usize,
    outcome: Option<Outcome>,
}

impl Control {
    fn new(stream: UnixStream, stop: Arc<AtomicBool>) -> Self {
        Self {
            stream,
            stop,
            state: Mutex::default(),
        }
    }

    /// The outcome, once the launcher sent it or the channel ended. Never blocks.
    pub(crate) fn poll(&self) -> Option<Outcome> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while state.outcome.is_none() {
            let filled = state.filled;
            match (&self.stream).read(&mut state.message[filled..]) {
                Ok(0) => state.outcome = Some(self.lost()),
                Ok(read) => {
                    state.filled += read;
                    if state.filled == MESSAGE {
                        state.outcome = Some(if state.message[0] == STATUS {
                            Outcome::Exited(ExitStatus::from_raw(i32::from_le_bytes(payload(
                                &state.message,
                            ))))
                        } else {
                            self.lost()
                        });
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => state.outcome = Some(self.lost()),
            }
        }
        state.outcome
    }

    fn lost(&self) -> Outcome {
        Outcome::Lost {
            stop_requested: self.stop.load(Ordering::Relaxed),
        }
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
                return self.give_up();
            }
        }
    }

    /// Waits on the runtime's reactor until [`poll`](Self::poll) has an outcome.
    pub(crate) async fn wait(&self) -> Outcome {
        loop {
            if let Some(outcome) = self.poll() {
                return outcome;
            }
            let Ok(readable) = tokio::io::unix::AsyncFd::with_interest(
                Borrowed(self.stream.as_raw_fd()),
                tokio::io::Interest::READABLE,
            ) else {
                return self.give_up();
            };
            if readable.readable().await.is_err() {
                return self.give_up();
            }
        }
    }

    /// The channel can no longer be waited on: the target is treated as lost.
    fn give_up(&self) -> Outcome {
        let lost = self.lost();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        *state.outcome.get_or_insert(lost)
    }
}

/// A descriptor the control owns, registered with the reactor for one wait.
struct Borrowed(RawFd);

impl AsRawFd for Borrowed {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

/// Runs the launcher when this image was executed as one, and never returns
/// then. Darwin passes an initializer the arguments and environment of `main`.
extern "C" fn entry(argc: c_int, argv: *const *const c_char, envp: *const *const c_char) {
    // SAFETY: `argv` holds `argc` valid C strings, as the loader passes them.
    unsafe {
        if argc < 5 || CStr::from_ptr(*argv.add(1)) != MARKER {
            return;
        }
        let fault = if CStr::from_ptr(*argv.add(2)) == Fault::EXIT_BEFORE_READY {
            Fault::ExitBeforeReady
        } else {
            Fault::None
        };
        let control = CStr::from_ptr(*argv.add(3))
            .to_str()
            .ok()
            .and_then(|fd| fd.parse::<RawFd>().ok());
        let Some(control) = control.filter(|&fd| fd > 2) else {
            libc::_exit(LAUNCHER_FAILED);
        };
        run(control, fault, argv.add(4), envp)
    }
}

/// The launcher. `target` is the target's NUL-terminated argument vector.
unsafe fn run(
    control: RawFd,
    fault: Fault,
    target: *const *const c_char,
    envp: *const *const c_char,
) -> ! {
    // SAFETY: system calls on descriptors and buffers this process owns, and
    // on the argument and environment vectors the loader passed.
    unsafe {
        let mut unblocked: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut unblocked);
        libc::sigprocmask(libc::SIG_SETMASK, &unblocked, std::ptr::null_mut());
        for signal in STOP_SIGNALS {
            libc::signal(signal, libc::SIG_IGN);
        }
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        close_other_descriptors(control);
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
        // Registered before the spawn, so the target's exit cannot be missed.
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
        match spawn(target, envp) {
            Ok(child) => {
                for stream in 0..=2 {
                    libc::close(stream);
                }
                if !send(control, EXECUTED, 0) {
                    libc::kill(0, libc::SIGKILL);
                    libc::_exit(LAUNCHER_FAILED);
                }
                supervise(control, queue, child)
            }
            Err(error) => {
                // Nothing runs; the owner kills and reaps the launcher.
                send(control, EXEC_FAILED, error);
                let mut byte = [0];
                while read_byte(control, &mut byte) > 0 {}
                libc::_exit(LAUNCHER_FAILED)
            }
        }
    }
}

unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: c_int,
    ) -> c_int;
}

/// Spawns the target in this group with only the standard streams, the stop
/// signals at their default action and no signal blocked. The pid, or the error
/// of executing it.
unsafe fn spawn(
    target: *const *const c_char,
    envp: *const *const c_char,
) -> Result<libc::pid_t, c_int> {
    // SAFETY: the attribute and action objects are initialised before use and
    // destroyed after; `target` and `envp` are NUL-terminated vectors.
    unsafe {
        let mut attributes: libc::posix_spawnattr_t = std::ptr::null_mut();
        let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        let error = libc::posix_spawnattr_init(&mut attributes);
        if error != 0 {
            return Err(error);
        }
        let error = libc::posix_spawn_file_actions_init(&mut actions);
        if error != 0 {
            libc::posix_spawnattr_destroy(&mut attributes);
            return Err(error);
        }
        let mut defaults: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut defaults);
        for signal in STOP_SIGNALS.into_iter().chain([libc::SIGCHLD]) {
            libc::sigaddset(&mut defaults, signal);
        }
        let mut unblocked: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut unblocked);
        let flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT
            | libc::POSIX_SPAWN_SETSIGDEF
            | libc::POSIX_SPAWN_SETSIGMASK;
        let mut error = libc::posix_spawnattr_setflags(&mut attributes, flags as libc::c_short);
        for done in [
            libc::posix_spawnattr_setsigdefault(&mut attributes, &defaults),
            libc::posix_spawnattr_setsigmask(&mut attributes, &unblocked),
            posix_spawn_file_actions_addinherit_np(&mut actions, 0),
            posix_spawn_file_actions_addinherit_np(&mut actions, 1),
            posix_spawn_file_actions_addinherit_np(&mut actions, 2),
        ] {
            if error == 0 {
                error = done;
            }
        }
        let mut child: libc::pid_t = 0;
        if error == 0 {
            error = libc::posix_spawnp(
                &mut child,
                *target,
                &actions,
                &attributes,
                target.cast::<*mut c_char>(),
                envp.cast::<*mut c_char>(),
            );
        }
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attributes);
        if error == 0 { Ok(child) } else { Err(error) }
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
/// descriptor limit when the list does not fit.
unsafe fn close_other_descriptors(control: RawFd) {
    const ENTRIES: usize = 4096;
    let mut listing = [libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    }; ENTRIES];
    let size = (ENTRIES * size_of::<libc::proc_fdinfo>()) as c_int;
    // SAFETY: lists into a stack buffer of `size` bytes.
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
