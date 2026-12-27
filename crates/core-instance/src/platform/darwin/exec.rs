//! The exec of the handoff: `posix_spawn` with `POSIX_SPAWN_SETEXEC` (ADR 0054 D1, item 1).
//!
//! The same process becomes the successor (same pid and start time). With
//! `POSIX_SPAWN_CLOEXEC_DEFAULT` the kernel closes every descriptor the call does not name, so
//! the inherited set is exactly the standard streams and the allowlist, also when another thread
//! made a descriptor without atomic `CLOEXEC` (macOS has no `pipe2`, `accept4` or
//! `SOCK_CLOEXEC`). The signal mask and the default dispositions are set explicitly.
use super::cvt_code;
use std::{
    ffi::{CString, OsStr, OsString},
    io,
    os::{fd::RawFd, unix::ffi::OsStrExt},
    path::Path,
    ptr,
};

unsafe extern "C" {
    // `<spawn.h>`, Apple extension; not in the `libc` crate.
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
}

fn cstring(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

struct Attributes(libc::posix_spawnattr_t);
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: initialised by `posix_spawnattr_init`.
        unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
    }
}
struct Actions(libc::posix_spawn_file_actions_t);
impl Drop for Actions {
    fn drop(&mut self) {
        // SAFETY: initialised by `posix_spawn_file_actions_init`.
        unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
    }
}

/// Replaces this process's image with `path`, with `argv` (including `argv[0]`) and `envp`
/// (`KEY=value` entries), inheriting exactly the open standard streams and `inherit`, with
/// `mask` as the signal mask and the signals of `defaults` reset to their default action.
///
/// `POSIX_SPAWN_SETEXEC` refuses (`EBADF`) to inherit a descriptor that still has `FD_CLOEXEC`,
/// so the flag is cleared on the open standard streams and `inherit` just before the call and restored when the call fails.
/// The caller holds its spawn fence: no other thread may fork while the flag is clear.
///
/// Returns only on failure, with the process unchanged apart from the restored flags.
pub fn set_exec(
    path: &Path,
    argv: &[OsString],
    envp: &[OsString],
    inherit: &[RawFd],
    mask: &libc::sigset_t,
    defaults: &libc::sigset_t,
) -> io::Error {
    match Prepared::new(path, argv, envp, inherit, mask, defaults) {
        Ok(mut prepared) => prepared.exec(),
        Err(error) => error,
    }
}

/// Everything [`set_exec`] allocates, built ahead of the exec, so that the exec itself under
/// the caller's final fence is system calls only.
pub struct Prepared {
    program: CString,
    _argv: Vec<CString>,
    _envp: Vec<CString>,
    argv_ptrs: Vec<*mut libc::c_char>,
    envp_ptrs: Vec<*mut libc::c_char>,
    attributes: Attributes,
    actions: Actions,
    targets: Vec<RawFd>,
    saved: Vec<(RawFd, libc::c_int)>,
}

impl Prepared {
    /// Builds the strings, pointer arrays, attributes and file actions of the exec described
    /// at [`set_exec`]. The descriptors of `inherit` must stay open until the exec.
    ///
    /// # Errors
    /// A string holds a NUL byte, or the attributes or file actions could not be set.
    pub fn new(
        path: &Path,
        argv: &[OsString],
        envp: &[OsString],
        inherit: &[RawFd],
        mask: &libc::sigset_t,
        defaults: &libc::sigset_t,
    ) -> io::Result<Self> {
        let program = cstring(path.as_os_str())?;
        let argv = argv
            .iter()
            .map(|a| cstring(a))
            .collect::<io::Result<Vec<_>>>()?;
        let envp = envp
            .iter()
            .map(|e| cstring(e))
            .collect::<io::Result<Vec<_>>>()?;
        let pointers = |items: &[CString]| {
            items
                .iter()
                .map(|c| c.as_ptr().cast_mut())
                .chain([ptr::null_mut()])
                .collect::<Vec<_>>()
        };
        let (argv_ptrs, envp_ptrs) = (pointers(&argv), pointers(&envp));

        // SAFETY: the zeroed handles are initialised before use and destroyed by the guards.
        let mut attributes = Attributes(unsafe { std::mem::zeroed() });
        cvt_code(unsafe { libc::posix_spawnattr_init(&mut attributes.0) })?;
        let flags = libc::POSIX_SPAWN_SETEXEC
            | libc::POSIX_SPAWN_CLOEXEC_DEFAULT
            | libc::POSIX_SPAWN_SETSIGMASK
            | libc::POSIX_SPAWN_SETSIGDEF;
        cvt_code(unsafe {
            libc::posix_spawnattr_setflags(&mut attributes.0, flags as libc::c_short)
        })?;
        cvt_code(unsafe { libc::posix_spawnattr_setsigmask(&mut attributes.0, mask) })?;
        cvt_code(unsafe { libc::posix_spawnattr_setsigdefault(&mut attributes.0, defaults) })?;
        let mut actions = Actions(unsafe { std::mem::zeroed() });
        cvt_code(unsafe { libc::posix_spawn_file_actions_init(&mut actions.0) })?;
        // A closed standard stream cannot be inherited; it stays closed in the successor. An
        // open one is inherited like the allowlist, so its FD_CLOEXEC is cleared and restored
        // too.
        // SAFETY: F_GETFD only reads the flag.
        let stdio = (0..3).filter(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0);
        let targets: Vec<RawFd> = stdio.chain(inherit.iter().copied()).collect();
        for &fd in &targets {
            cvt_code(unsafe { posix_spawn_file_actions_addinherit_np(&mut actions.0, fd) })?;
        }
        Ok(Self {
            program,
            _argv: argv,
            _envp: envp,
            argv_ptrs,
            envp_ptrs,
            attributes,
            actions,
            saved: Vec::with_capacity(targets.len()),
            targets,
        })
    }

    /// Clears `FD_CLOEXEC` on the open standard streams and the inherited descriptors and
    /// replaces this process's image. Returns only on failure, after restoring those flags. No
    /// allocation: the buffers were reserved by [`Prepared::new`].
    pub fn exec(&mut self) -> io::Error {
        match self.attempt() {
            Ok(()) => io::Error::other("posix_spawn with SETEXEC returned without an error"),
            Err(error) => error,
        }
    }

    fn attempt(&mut self) -> io::Result<()> {
        self.saved.clear();
        for &fd in &self.targets {
            // SAFETY: F_GETFD only reads the flag.
            let old = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if old < 0 {
                return Err(io::Error::last_os_error());
            }
            self.saved.push((fd, old));
        }
        for &(fd, old) in &self.saved {
            // SAFETY: clears FD_CLOEXEC on a descriptor the caller keeps open.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, old & !libc::FD_CLOEXEC) } < 0 {
                let error = io::Error::last_os_error();
                self.restore();
                return Err(error);
            }
        }
        // SAFETY: every pointer is valid and NUL-terminated for the duration of the call; with
        // SETEXEC the call returns only on failure.
        let code = unsafe {
            libc::posix_spawn(
                ptr::null_mut(),
                self.program.as_ptr(),
                &self.actions.0,
                &self.attributes.0,
                self.argv_ptrs.as_ptr(),
                self.envp_ptrs.as_ptr(),
            )
        };
        self.restore();
        cvt_code(code)
    }

    fn restore(&self) {
        for &(fd, old) in &self.saved {
            // SAFETY: restores the flag read above on a descriptor the caller keeps open.
            unsafe { libc::fcntl(fd, libc::F_SETFD, old) };
        }
    }
}
