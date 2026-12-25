//! SPIKE ONLY: the Unix names of this crate as types and signatures for a Windows `cargo check`.
//! Nothing here works; every call panics. It exists so that the errors behind the missing Unix
//! API become visible. See spike/README.md.
#![allow(unused_variables, non_camel_case_types, non_snake_case, clippy::all)]
#![cfg(windows)]
pub use ::libc::*;

pub type pid_t = i32;
pub type uid_t = u32;
pub type mode_t = u32;
#[derive(Clone, Copy)]
#[repr(C)]
pub struct sigset_t(u64);
macro_rules! numbers { ($($name:ident = $value:literal),* $(,)?) => { $(pub const $name: c_int = $value;)* }; }
numbers!(
    SIGKILL = 9, SIGPIPE = 13, SIGCHLD = 17, SIGHUP = 1, SIG_BLOCK = 0, SIG_UNBLOCK = 1, SIG_SETMASK = 2,
    O_NONBLOCK = 0o4000, O_CLOEXEC = 0o2000000, O_NOFOLLOW = 0o400000, O_NOCTTY = 0o400, O_DIRECTORY = 0o200000,
    F_GETFD = 1, F_SETFD = 2, F_GETFL = 3, F_SETFL = 4, FD_CLOEXEC = 1, AT_FDCWD = -100, ESTALE = 116, _SC_ARG_MAX = 0,
);
macro_rules! calls { ($($name:ident($($arg:ident: $type:ty),*) -> $out:ty),* $(,)?) => { $(
    /// # Safety
    /// Never call it.
    pub unsafe fn $name($($arg: $type),*) -> $out { unimplemented!() }
)* }; }
calls!(
    kill(pid: pid_t, signal: c_int) -> c_int,
    getppid() -> pid_t,
    sysconf(name: c_int) -> c_long,
    getuid() -> uid_t,
    geteuid() -> uid_t,
    setsid() -> pid_t,
    setpgid(pid: pid_t, group: pid_t) -> c_int,
    fcntl(fd: c_int, command: c_int, arg: c_int) -> c_int,
    mkfifo(path: *const c_char, mode: mode_t) -> c_int,
    sigemptyset(set: *mut sigset_t) -> c_int,
    sigfillset(set: *mut sigset_t) -> c_int,
    sigaddset(set: *mut sigset_t, signal: c_int) -> c_int,
    sigprocmask(how: c_int, set: *const sigset_t, old: *mut sigset_t) -> c_int,
    pthread_sigmask(how: c_int, set: *const sigset_t, old: *mut sigset_t) -> c_int,
);
