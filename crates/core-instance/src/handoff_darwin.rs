//! The exec boundary on aarch64-darwin (ADR 0054 D1). The record, the ticket's format, the
//! checks and their order are the Linux ones; only the primitives differ: the ticket is a pipe
//! (`platform::darwin::ticket`), the lock is proved by locking again (`lock`), the build is the
//! image pinned at entry (`image`), and the exec is `posix_spawn` with `POSIX_SPAWN_SETEXEC`
//! (`exec`), which passes exactly the standard streams, the lifetime descriptor and the ticket.
use super::{HANDOFF_FORMAT_VERSION, HandoffEntry, HandoffRecord, Ticket};
use crate::{
    ConfigIdentity, InheritedHandoffProof, Instance,
    platform::darwin::{exec, image, lock, process, signals, ticket},
    reap_socket, regular, unsafe_path,
};
use std::{
    convert::Infallible,
    ffi::OsString,
    fs::File,
    io, mem,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
    ptr,
};

const SHUTDOWN: [libc::c_int; 2] = [libc::SIGINT, libc::SIGTERM];

/// The shutdown-signal policy established before the first thread: `SIGINT`, `SIGTERM` and the
/// signal reader's stop signal blocked on the only thread (every later thread inherits the mask)
/// and their default dispositions. There is deliberately no Drop that unblocks them.
pub struct BlockedShutdownSignals {
    _private: (),
}

impl BlockedShutdownSignals {
    /// # Errors
    /// The process already has another thread, or the mask or a disposition could not be set.
    pub fn at_entry() -> io::Result<Self> {
        signals::block_at_entry()?;
        Ok(Self { _private: () })
    }

    /// What macOS lets the exec check of the entry policy: the default dispositions and the
    /// calling thread's mask. Another thread's mask cannot be read (ADR 0054 gap 2); no code
    /// unblocks the signals (`scripts/check-signal-mask.sh`), and the exec sets the successor's
    /// mask itself.
    fn verify_masks(&self) -> io::Result<()> {
        for signal in SHUTDOWN {
            // SAFETY: reads the current disposition into a local sigaction.
            let mut action: libc::sigaction = unsafe { mem::zeroed() };
            if unsafe { libc::sigaction(signal, ptr::null(), &mut action) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if action.sa_sigaction != libc::SIG_DFL {
                return Err(io::Error::other(
                    "shutdown handler replaced the entry policy",
                ));
            }
        }
        shutdown_blocked()
    }
}

fn shutdown_blocked() -> io::Result<()> {
    for signal in SHUTDOWN {
        if !signals::is_blocked(signal)? {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "every thread must inherit the shutdown-signal mask",
            ));
        }
    }
    Ok(())
}

fn set_cloexec(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: F_SETFD only changes the flag of a descriptor owned by the caller.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl HandoffEntry {
    /// # Safety
    /// Call at single-threaded process entry, before the process opens any descriptor of its own
    /// (the signal observer's kqueue, the pinned image). Both descriptors must be exclusively
    /// transferred from the OS (not owned by another Rust object). On error the caller must
    /// terminate, never try ordinary acquire.
    pub unsafe fn inspect(lifetime: i32, ticket: i32) -> io::Result<Self> {
        if process::thread_count()? != 1 || lifetime < 3 || ticket < 3 || lifetime == ticket {
            return Err(unsafe_path());
        }
        let fds = process::descriptors()?;
        if !fds.iter().any(|(fd, _)| *fd == lifetime)
            || !fds.iter().any(|(fd, _)| *fd == ticket)
            || fds
                .iter()
                .any(|(fd, _)| *fd > 2 && *fd != lifetime && *fd != ticket)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected inherited descriptors",
            ));
        }
        // SAFETY: caller transfers exclusive ownership; existence was checked.
        let lifetime = unsafe { File::from_raw_fd(lifetime) };
        let ticket = unsafe { OwnedFd::from_raw_fd(ticket) };
        set_cloexec(lifetime.as_raw_fd())?;
        set_cloexec(ticket.as_raw_fd())?;
        // A FIFO whose writer is closed, read without blocking within the limit; consumed and
        // closed here, so it cannot leak into a second exec.
        let data = ticket::read(ticket)?;
        let ticket: Ticket = serde_json::from_slice(&data)?;
        ticket.record.validate()?;
        ticket.validate_lifetime(&lifetime.metadata()?)?;
        shutdown_blocked().map_err(|_| unsafe_path())?;
        Ok(Self { lifetime, ticket })
    }
}

impl Instance {
    pub(super) fn adopt_handoff_inner(
        config: &ConfigIdentity,
        ipc_parent: &Path,
        entry: HandoffEntry,
        before_elf: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<(Self, InheritedHandoffProof)> {
        let HandoffEntry { lifetime, ticket } = entry;
        let record = ticket.record;
        record.validate()?;
        before_elf()?;
        if record.config_identity != config.identity()
            || record.successor_build != image::running()?.identity()
        {
            return Err(unsafe_path());
        }
        regular(&lifetime, &config.lifetime_path())?;
        if !rustix::fs::fcntl_getfl(&lifetime)?.contains(rustix::fs::OFlags::RDWR) {
            return Err(unsafe_path());
        }
        lock::hold_exclusive(&lifetime).map_err(|_| unsafe_path())?;
        if process::thread_count()? != 1 {
            return Err(unsafe_path());
        }
        let socket = config.socket(ipc_parent)?;
        reap_socket(&socket)?;
        let proof = InheritedHandoffProof::new(
            record.restart_id,
            record.config_identity,
            record.successor_epoch,
            record.nonce_hash,
            record.successor_build,
        );
        Ok((
            Self {
                identity: config.identity().to_owned(),
                socket,
                config: config.clone(),
                _lifetime: lifetime,
                cold_proof: None,
            },
            proof,
        ))
    }

    /// All allocation, validation, serialization and ticket I/O finish here, while the owner
    /// heartbeat is still running. No flags or signal dispositions are changed here.
    pub fn prepare_exec_handoff<'a>(
        &'a self,
        signals: &BlockedShutdownSignals,
        path: &Path,
        args: &[OsString],
        record: HandoffRecord,
    ) -> io::Result<PreparedExec<'a>> {
        record.validate()?;
        if record.config_identity != self.identity {
            return Err(unsafe_path());
        }
        preflight_exec()?;
        signals.verify_masks()?;
        let mut argv = vec![path.as_os_str().to_owned()];
        for arg in args {
            if arg.as_bytes().starts_with(b"--launch-fd")
                || arg.as_bytes().starts_with(b"--handoff-")
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "stale handoff/launch argument",
                ));
            }
            argv.push(arg.clone());
        }
        let env = std::env::vars_os()
            .map(|(mut entry, value)| {
                entry.push("=");
                entry.push(value);
                entry
            })
            .collect::<Vec<_>>();
        let meta = self._lifetime.metadata()?;
        let ticket = Ticket {
            version: HANDOFF_FORMAT_VERSION,
            pid: std::process::id(),
            device: meta.dev(),
            inode: meta.ino(),
            record,
        };
        let ticket = ticket::write(&serde_json::to_vec(&ticket)?)?;
        let lifetime = self._lifetime.as_raw_fd();
        argv.extend([
            "--handoff-lifetime-fd".into(),
            lifetime.to_string().into(),
            "--handoff-ticket-fd".into(),
            ticket.as_raw_fd().to_string().into(),
        ]);
        let mask = signals::inbox_mask();
        let spawn = exec::Prepared::new(
            path,
            &argv,
            &env,
            &[lifetime, ticket.as_raw_fd()],
            &mask,
            &mask,
        )?;
        Ok(PreparedExec {
            _instance: self,
            _ticket: ticket,
            spawn,
        })
    }
}

/// Owned heavy-preparation result, lifetime-bound to the lifetime lock. The strings, pointer
/// arrays, spawn attributes and the ticket's read end cannot disappear before the raw call.
/// Preparing alone grants no exec right.
pub struct PreparedExec<'a> {
    _instance: &'a Instance,
    _ticket: OwnedFd,
    spawn: exec::Prepared,
}

impl PreparedExec<'_> {
    /// # Safety
    /// The caller must stop the signal reader, check pending signals and its exec-prohibition
    /// latch immediately before this call, and hold the final spawn fence: no other thread may
    /// fork while the inherited descriptors' `FD_CLOEXEC` is clear.
    pub unsafe fn raw_exec(mut self) -> io::Result<Infallible> {
        // SAFETY: same final-fence contract as this method.
        let error = unsafe { self.raw_exec_under_latch() };
        self.restore_failed_exec()?;
        Err(error)
    }

    /// The syscall-only portion of `raw_exec`: no allocation, cleanup or formatting, including
    /// on error.
    ///
    /// # Safety
    /// As `raw_exec`. A returned error is not permission to resume business.
    pub unsafe fn raw_exec_under_latch(&mut self) -> io::Error {
        self.spawn.exec()
    }

    /// The failed exec already restored the flags it cleared (`exec::Prepared::exec`), so there
    /// is nothing left to restore; kept so the failure path is the Linux one.
    pub fn restore_failed_exec(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Preflight the exec's resources without changing flags: the descriptor listing and a pipe for
/// the ticket.
pub fn preflight_exec() -> io::Result<()> {
    let check = || -> io::Result<()> {
        process::descriptors()?;
        drop(ticket::write(&[])?);
        Ok(())
    };
    check().map_err(|e| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("cannot guarantee handoff FD inheritance: {e}"),
        )
    })
}
