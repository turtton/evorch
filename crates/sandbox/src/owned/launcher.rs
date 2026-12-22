//! The macOS launcher between an owner and its target (ADR 0052, step 5).
//!
//! Every non-PTY launch of the macOS owner adapter goes through it. The
//! launcher is a small C program (`launcher/launcher.c`) that the build
//! compiles and this library embeds, installed in the user's cache directory
//! and verified before every launch (see `Installation`). The
//! standard library forks, sets up the standard streams, the directory and the
//! environment of the target, and executes the launcher with the fault seam,
//! the control descriptor and the target's program and arguments, all prepared
//! before the fork.
//!
//! A separate image rather than a re-exec of the current binary: the kernel
//! validates the whole image on every exec, at about a millisecond per
//! megabyte, so a re-exec of the core or of a test harness (hundreds of
//! megabytes in a debug build) added that much to every launch. The launcher
//! is a fresh, single-threaded image, and it starts the target with
//! `posix_spawnp`, which runs no `pthread_atfork` handler; the target's
//! arguments and environment are the ones it was executed with.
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
//!    gone) stops the group: the launcher kills every other member, reaps its
//!    own child and exits only once the kernel lists no member but itself
//!    (ADR 0053 D4), so a restarted core that finds it running waits for it and
//!    one that finds it gone knows the group is empty (`crate::group`);
//! 5. once the target exited it reaps it, sends its status and keeps running,
//!    so the group id stays reserved, until end-of-file stops the group as in 4;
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
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            ffi::OsStrExt as _, net::UnixStream, process::CommandExt as _,
            process::ExitStatusExt as _,
        },
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use super::OwnedCommand;

const READY: u8 = b'R';
const ACK: u8 = b'A';
const EXECUTED: u8 = b'X';
const EXEC_FAILED: u8 = b'E';
const STATUS: u8 = b'S';
/// A message of the launcher: its tag and four little-endian bytes.
const MESSAGE: usize = 5;
/// The launcher's own exit status when it stops before executing anything.
/// The owner never reads it as a result.
#[cfg(test)]
const LAUNCHER_FAILED: i32 = 125;

/// The launcher image, compiled by the build script.
const IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/evorch-sandbox-launcher"));

/// A failure injected into the launcher for the lifetime tests, passed to it
/// as its second argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Fault {
    None,
    ExitBeforeReady,
    /// Exits after the acknowledgement without any execution report.
    ExitAfterAck,
    /// Sends part of the execution report, then exits.
    TruncateExecReport,
}

impl Fault {
    const ARGUMENTS: [&CStr; 4] = [
        c"run",
        c"exit-before-ready",
        c"exit-after-ack",
        c"truncate-exec-report",
    ];

    fn argument(self) -> &'static CStr {
        Self::ARGUMENTS[match self {
            Self::None => 0,
            Self::ExitBeforeReady => 1,
            Self::ExitAfterAck => 2,
            Self::TruncateExecReport => 3,
        }]
    }
}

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
    prepare_in(installation()?, command, fault)
}

/// [`prepare_with`], with the launcher of `installation`.
pub(crate) fn prepare_in(
    installation: &Installation,
    command: &mut OwnedCommand,
    fault: Fault,
) -> io::Result<(Command, Pending)> {
    prepare_raw(installation, fault, |program, leading| {
        command.raw_through(program, leading)
    })
}

/// The command that starts the PTY job `command` through the launcher on the
/// pseudo-terminal device `terminal`: its standard streams are the terminal,
/// and the launcher, which leads the new session, takes the terminal as the
/// session's controlling terminal before it is executed. The target, which
/// the launcher starts in the same session and group, inherits it.
///
/// # Errors
/// As [`prepare`], or the terminal cannot be duplicated.
pub(crate) fn prepare_pty(
    command: &OwnedCommand,
    terminal: &std::fs::File,
) -> io::Result<(Command, Pending)> {
    prepare_pty_with(command, terminal, Fault::None)
}

pub(crate) fn prepare_pty_with(
    command: &OwnedCommand,
    terminal: &std::fs::File,
    fault: Fault,
) -> io::Result<(Command, Pending)> {
    let (mut raw, pending) = prepare_raw(installation()?, fault, |program, leading| {
        command.pty_through(program, leading, terminal)
    })?;
    // SAFETY: one async-signal-safe call in the forked child, after the launch
    // policy's `setsid` (hooks run in order) and after the standard streams
    // were set to the terminal.
    unsafe {
        raw.pre_exec(|| {
            if libc::ioctl(0, libc::TIOCSCTTY.into(), 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((raw, pending))
}

/// The launcher's command, as `build` makes it from the launcher's path and
/// its leading arguments, under the launch policy, with the control channel.
fn prepare_raw(
    installation: &Installation,
    fault: Fault,
    build: impl FnOnce(&Path, &[&OsStr]) -> io::Result<Command>,
) -> io::Result<(Command, Pending)> {
    let (owner, launcher) = UnixStream::pair()?;
    // Above the standard streams, which the child's stdio setup replaces.
    // Close-on-exec, so no other child keeps it; only this launch's child
    // clears the flag on its own copy.
    let launcher = dup_above_standard_streams(&launcher)?;
    let control = launcher.as_raw_fd();
    let control_argument = control.to_string();
    let mut raw = build(
        &installation.executable()?,
        &[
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

/// The arguments a launch puts before the target's argv, at their largest
/// (the longest fault, the widest descriptor), for sizing the launcher's
/// `execve` against `ARG_MAX`.
///
/// # Errors
/// The launcher cannot be installed.
pub(crate) fn exec_prefix() -> io::Result<Vec<std::ffi::OsString>> {
    let widest_fault = Fault::ARGUMENTS
        .into_iter()
        .max_by_key(|fault| fault.to_bytes().len())
        .unwrap_or(c"run");
    Ok(vec![
        installation()?.executable()?.into_os_string(),
        OsStr::from_bytes(widest_fault.to_bytes()).to_owned(),
        libc::c_int::MAX.to_string().into(),
    ])
}

/// Refuses a sandboxed launch whose boundary lets the sandbox write the
/// launcher or one of its ancestors: the launcher runs outside the sandbox, so
/// a sandbox that could replace it would escape. Paths are compared as they
/// are and ignoring case (APFS is usually case-insensitive), so a mismatch
/// refuses rather than allows.
///
/// # Errors
/// The launcher cannot be installed, or lies inside one of `writable`.
pub(crate) fn check_outside<'a>(writable: impl IntoIterator<Item = &'a Path>) -> io::Result<()> {
    outside(&installation()?.executable()?, writable)
}

fn outside<'a>(launcher: &Path, writable: impl IntoIterator<Item = &'a Path>) -> io::Result<()> {
    let folded = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    for root in writable {
        if launcher.starts_with(root) || folded(launcher).starts_with(folded(root)) {
            return Err(io::Error::other(format!(
                "the sandbox launcher {} lies inside the writable region {}; \
                 a sandboxed command could replace it",
                launcher.display(),
                root.display()
            )));
        }
    }
    Ok(())
}

/// Where the launcher is installed, and the copy in use.
///
/// The launcher runs outside the sandbox with the user's rights, and a
/// sandboxed command runs as the same user, so ownership alone does not keep
/// it from the sandbox; its location does. It is installed in the user's
/// cache directory (`confstr(_CS_DARWIN_USER_CACHE_DIR)`), apart from the
/// temporary directory that holds the scratch, and every sandboxed launch
/// refuses a boundary that could write it ([`check_outside`]). Every launch
/// verifies the copy again before executing it: no link on its path, every
/// ancestor a directory that only its owner (the user or root) can write, the
/// file a regular file of the user that no one else can write, and its bytes
/// those of this build's image. A copy that fails is replaced; a directory
/// that fails fails the launch.
#[derive(Debug)]
pub(crate) struct Installation {
    directory: PathBuf,
    installed: Mutex<Option<PathBuf>>,
}

/// The installation in the user's cache directory, found once per process.
fn installation() -> io::Result<&'static Installation> {
    static DEFAULT: OnceLock<Result<Installation, String>> = OnceLock::new();
    DEFAULT
        .get_or_init(|| {
            user_cache_directory()
                .map(|cache| Installation::new(cache.join("evorch-sandbox-launcher")))
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| {
            io::Error::other(format!(
                "the user cache directory for the sandbox launcher cannot be found: {error}"
            ))
        })
}

fn user_cache_directory() -> io::Result<PathBuf> {
    let mut buffer = [0_u8; libc::PATH_MAX as usize];
    // SAFETY: writes at most `buffer.len()` bytes into the buffer.
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_CACHE_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if length == 0 || length > buffer.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(OsStr::from_bytes(&buffer[..length - 1])))
}

impl Installation {
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            installed: Mutex::new(None),
        }
    }

    /// The launcher for one launch, verified now and installed when the copy
    /// in use is missing or fails verification.
    ///
    /// # Errors
    /// The directory fails verification, or the launcher cannot be written.
    pub(crate) fn executable(&self) -> io::Result<PathBuf> {
        let mut installed = self
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(path) = installed.as_ref().filter(|path| verify(path).is_ok()) {
            return Ok(path.clone());
        }
        *installed = None;
        let path = install(&self.directory).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("the sandbox launcher cannot be installed: {error}"),
            )
        })?;
        *installed = Some(path.clone());
        Ok(path)
    }
}

/// Writes the launcher into `directory` under the digest of the image, unless
/// a copy there passes verification. A file is replaced by a rename, so a
/// launch that runs the old copy is not disturbed.
fn install(directory: &Path) -> io::Result<PathBuf> {
    use sha2::Digest as _;
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    if IMAGE.is_empty() {
        return Err(io::Error::other(
            "this build has no launcher image (it was not built on macOS)",
        ));
    }
    match std::fs::DirBuilder::new().mode(0o700).create(directory) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let directory = directory.canonicalize()?;
    private_directories(&directory)?;
    let digest: String = sha2::Sha256::digest(IMAGE)
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let path = directory.join(format!("launcher-{digest}"));
    if verify(&path).is_ok() {
        return Ok(path);
    }
    let mut staged = tempfile::Builder::new()
        .prefix(".launcher-")
        .tempfile_in(&directory)?;
    staged.write_all(IMAGE)?;
    staged
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o500))?;
    staged.persist(&path).map_err(|error| error.error)?;
    verify(&path)?;
    Ok(path)
}

/// The launcher at `path` may be executed: see [`Installation`]. The file is
/// opened without following a link, and its kind, owner, mode and bytes are
/// read from that one open file.
fn verify(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    private_directories(path.parent().unwrap_or(path))?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    // SAFETY: reads this process's real user id.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_file() || metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a regular file of this user that only this user can write",
            path.display()
        )));
    }
    let mut contents = Vec::with_capacity(IMAGE.len());
    file.read_to_end(&mut contents)?;
    if contents != IMAGE {
        return Err(io::Error::other(format!(
            "{} is not this build's launcher",
            path.display()
        )));
    }
    Ok(())
}

/// `directory` and each of its ancestors is a directory, not a link, owned by
/// this user or root and writable by no one else.
fn private_directories(directory: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    if !directory.is_absolute() {
        return Err(io::Error::other(format!(
            "{} is not an absolute path",
            directory.display()
        )));
    }
    // SAFETY: reads this process's real user id.
    let uid = unsafe { libc::getuid() };
    for ancestor in directory.ancestors() {
        let metadata = std::fs::symlink_metadata(ancestor)?;
        if !metadata.file_type().is_dir()
            || (metadata.uid() != uid && metadata.uid() != 0)
            || metadata.mode() & 0o022 != 0
        {
            return Err(io::Error::other(format!(
                "{} is not a directory that only its owner (this user or root) can change",
                ancestor.display()
            )));
        }
    }
    Ok(())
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
/// for it. The caller kills and reaps the launcher, and only then settles the
/// registration: confirmed when the launcher reported that the target could
/// not be executed, unconfirmed when the report is missing or cut short, since
/// the target may then have been started (ADR 0052, Launcher).
#[derive(Debug)]
pub(crate) struct Failed<R> {
    pub(crate) error: io::Error,
    pub(crate) registered: Option<R>,
    /// Whether nothing can have been executed, so a reap confirms the stop.
    pub(crate) confirmable: bool,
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
        self.handshake_gated(leader, stop, register, &|commit| commit())
    }

    /// [`handshake`](Self::handshake) whose acknowledgement goes through `gate`, which either
    /// refuses (nothing is acknowledged, so the launcher exits without executing anything and
    /// the refusal is the launch error) or runs the acknowledgement it is given. A gate that
    /// samples a cancel latch and holds it across that call leaves no moment in which a cancel
    /// is missed and the target is still started.
    ///
    /// # Errors
    /// As [`handshake`](Self::handshake), and the gate's refusal.
    pub(crate) fn handshake_gated<R>(
        self,
        leader: u32,
        stop: Arc<AtomicBool>,
        register: impl FnOnce() -> io::Result<R>,
        gate: &crate::process::CommitGate<'_>,
    ) -> Result<(Control, R), Failed<R>> {
        let Self {
            mut owner,
            launcher,
        } = self;
        drop(launcher);
        let failed = |error| Failed {
            error,
            registered: None,
            confirmable: true,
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
        let mut tried = false;
        let gated = gate(&mut || {
            tried = true;
            owner.write_all(&[ACK])
        });
        if let Err(error) = gated {
            return Err(Failed {
                error,
                registered: Some(registered),
                // A gate that refused before the acknowledgement was tried leaves a launcher
                // that executes nothing; once it was tried, as before, the stop is unconfirmed.
                confirmable: !tried,
            });
        }
        match executed(&mut owner) {
            Ok(target) => Ok((Control::new(owner, stop, target), registered)),
            Err(Unacknowledged { error, confirmable }) => Err(Failed {
                error,
                registered: Some(registered),
                confirmable,
            }),
        }
    }
}

/// Why an acknowledged launch did not reach a running, watched target.
struct Unacknowledged {
    error: io::Error,
    /// The launcher reported the exec error itself: nothing was executed.
    confirmable: bool,
}

/// Step 3's report, which carries the target's pid.
fn executed(owner: &mut UnixStream) -> Result<Arc<Target>, Unacknowledged> {
    let unconfirmed = |error| Unacknowledged {
        error,
        confirmable: false,
    };
    let mut executed = [0; MESSAGE];
    owner.read_exact(&mut executed).map_err(|error| {
        unconfirmed(io::Error::new(
            error.kind(),
            format!("the launcher gave no complete execution report: {error}"),
        ))
    })?;
    match executed[0] {
        EXECUTED => {
            owner.set_nonblocking(true).map_err(unconfirmed)?;
            Target::watch(i32::from_le_bytes(payload(&executed)))
                .map(Arc::new)
                .map_err(unconfirmed)
        }
        EXEC_FAILED => Err(Unacknowledged {
            error: io::Error::from_raw_os_error(i32::from_le_bytes(payload(&executed))),
            confirmable: true,
        }),
        _ => Err(unconfirmed(io::Error::other(
            "the launcher sent an unexpected execution report",
        ))),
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
    target: Arc<Target>,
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
    fn new(stream: UnixStream, stop: Arc<AtomicBool>, target: Arc<Target>) -> Self {
        Self {
            stream,
            stop,
            target,
            state: Mutex::default(),
        }
    }

    /// The target this launch started, for its group to stop.
    pub(crate) fn target(&self) -> Arc<Target> {
        Arc::clone(&self.target)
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
                            self.target.reaped();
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

/// The target of an acknowledged launch, watched by the owner. The target is
/// the launcher's child, so a group kill can take the launcher first and leave
/// the target dying a moment longer, or the target may have left the group.
/// A queue that reports the target's exit lets the owner stop it after the
/// group, and wait until it has exited, without signalling a reused pid: the
/// pid is the target's until the exit is reported.
#[derive(Debug)]
pub(crate) struct Target {
    pid: libc::pid_t,
    queue: OwnedFd,
    exited: AtomicBool,
}

impl Target {
    fn watch(pid: libc::pid_t) -> io::Result<Self> {
        if pid <= 0 {
            return Err(io::Error::other("the launcher reported no target"));
        }
        // SAFETY: a new queue, owned below.
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `queue` is a fresh descriptor that nothing else owns.
        let queue = unsafe { OwnedFd::from_raw_fd(queue) };
        let change = libc::kevent {
            ident: pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: registers one event on the queue this target owns.
        let registered = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        let exited = registered < 0;
        if exited && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            pid,
            queue,
            exited: AtomicBool::new(exited),
        })
    }

    /// The launcher reported the target's status: it was reaped.
    fn reaped(&self) {
        self.exited.store(true, Ordering::SeqCst);
    }

    /// Whether the target has exited; with `block`, waits until it has.
    fn has_exited(&self, block: bool) -> bool {
        let immediately = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        while !self.exited.load(Ordering::SeqCst) {
            // SAFETY: a zeroed kevent is a valid output buffer.
            let mut fired: libc::kevent = unsafe { std::mem::zeroed() };
            let timeout = if block {
                std::ptr::null()
            } else {
                &raw const immediately
            };
            // SAFETY: waits on this target's own queue into one stack event.
            let count = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    &mut fired,
                    1,
                    timeout,
                )
            };
            match count {
                0 => return false,
                count if count > 0 => self.reaped(),
                _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                // The queue cannot be read; nothing more can be learnt.
                _ => return !block,
            }
        }
        true
    }

    /// Called after the group was killed: kills the target itself unless it
    /// has exited, then waits until it has.
    pub(crate) fn stop(&self) {
        if !self.has_exited(false) {
            // SAFETY: the pid is the target's, whose exit is not reported yet.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            self.has_exited(true);
        }
    }
}

/// A descriptor the control owns, registered with the reactor for one wait.
struct Borrowed(RawFd);

impl AsRawFd for Borrowed {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

#[cfg(test)]
mod tests;
