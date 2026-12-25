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
    match prepare_and_exec(path, argv, envp, inherit, mask, defaults) {
        Ok(()) => io::Error::other("posix_spawn with SETEXEC returned without an error"),
        Err(error) => error,
    }
}

fn prepare_and_exec(
    path: &Path,
    argv: &[OsString],
    envp: &[OsString],
    inherit: &[RawFd],
    mask: &libc::sigset_t,
    defaults: &libc::sigset_t,
) -> io::Result<()> {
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
    cvt_code(unsafe { libc::posix_spawnattr_setflags(&mut attributes.0, flags as libc::c_short) })?;
    cvt_code(unsafe { libc::posix_spawnattr_setsigmask(&mut attributes.0, mask) })?;
    cvt_code(unsafe { libc::posix_spawnattr_setsigdefault(&mut attributes.0, defaults) })?;
    let mut actions = Actions(unsafe { std::mem::zeroed() });
    cvt_code(unsafe { libc::posix_spawn_file_actions_init(&mut actions.0) })?;

    let mut saved = Vec::new();
    // A closed standard stream cannot be inherited; it stays closed in the successor. An open
    // one is inherited like the allowlist, so its FD_CLOEXEC is cleared and restored too.
    // SAFETY: F_GETFD only reads the flag.
    let stdio = (0..3).filter(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0);
    for fd in stdio.chain(inherit.iter().copied()) {
        // SAFETY: F_GETFD only reads the flag.
        let old = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if old < 0 {
            return Err(io::Error::last_os_error());
        }
        saved.push((fd, old));
        cvt_code(unsafe { posix_spawn_file_actions_addinherit_np(&mut actions.0, fd) })?;
    }
    let restore = |saved: &[(RawFd, libc::c_int)]| {
        for &(fd, old) in saved {
            // SAFETY: restores the flag read above on a descriptor the caller keeps open.
            unsafe { libc::fcntl(fd, libc::F_SETFD, old) };
        }
    };
    for &(fd, old) in &saved {
        // SAFETY: clears FD_CLOEXEC on a descriptor the caller keeps open.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, old & !libc::FD_CLOEXEC) } < 0 {
            let error = io::Error::last_os_error();
            restore(&saved);
            return Err(error);
        }
    }
    // SAFETY: every pointer is valid and NUL-terminated for the duration of the call; with
    // SETEXEC the call returns only on failure.
    let code = unsafe {
        libc::posix_spawn(
            ptr::null_mut(),
            program.as_ptr(),
            &actions.0,
            &attributes.0,
            argv_ptrs.as_ptr(),
            envp_ptrs.as_ptr(),
        )
    };
    restore(&saved);
    cvt_code(code)
}
