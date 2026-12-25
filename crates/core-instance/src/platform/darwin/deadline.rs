//! The physical-adopt deadline on macOS (ADR 0054 D1 table, "Physical-adopt deadline"):
//! `setitimer(ITIMER_REAL)` with a `SIGALRM` handler that `_exit`s. macOS has neither POSIX
//! timers (`timer_create`) nor `sigtimedwait`.
//!
//! `SIGALRM` is process-directed. The process is single-threaded while the deadline is armed;
//! a thread created later (the watchdog that takes over) must block `SIGALRM`, so delivery stays
//! on the entry thread.
use super::cvt;
use std::{
    io, mem, ptr,
    sync::atomic::{AtomicI32, Ordering},
};

static EXIT_CODE: AtomicI32 = AtomicI32::new(1);

extern "C" fn expired(_: libc::c_int) {
    // SAFETY: an atomic load and _exit are async-signal-safe. No cleanup may run: it could
    // release the inherited lifetime lock's description to an unrelated process.
    unsafe { libc::_exit(EXIT_CODE.load(Ordering::SeqCst)) }
}

/// The current `CLOCK_MONOTONIC` time in nanoseconds, the clock of the ticket's deadline.
///
/// # Errors
/// The clock could not be read.
pub fn monotonic_now_ns() -> io::Result<u64> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes the local timespec.
    cvt(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) })?;
    Ok(now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64)
}

/// The armed deadline. Disarm it once adoption completed.
#[derive(Debug)]
pub struct Deadline(());

/// Arms a one-shot timer that ends the process with `exit_code` at the absolute
/// `CLOCK_MONOTONIC` time `deadline_ns` (never "now plus a fresh budget"). A deadline already
/// passed fires at once.
///
/// # Errors
/// The process has more than one thread, or the handler or the timer could not be set.
pub fn arm(deadline_ns: u64, exit_code: libc::c_int) -> io::Result<Deadline> {
    if super::process::thread_count()? != 1 {
        return Err(io::Error::other(
            "the physical-adopt deadline must be armed while single-threaded",
        ));
    }
    EXIT_CODE.store(exit_code, Ordering::SeqCst);
    // SAFETY: installs an async-signal-safe handler for SIGALRM.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = expired as *const () as libc::sighandler_t;
    unsafe { libc::sigemptyset(&mut action.sa_mask) };
    cvt(unsafe { libc::sigaction(libc::SIGALRM, &action, ptr::null_mut()) })?;
    let mut alarm: libc::sigset_t = unsafe { mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut alarm);
        libc::sigaddset(&mut alarm, libc::SIGALRM);
    }
    super::cvt_code(unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &alarm, ptr::null_mut()) })?;
    // setitimer is relative; the smallest positive value stands for "already passed" (a zero
    // value would disarm the timer instead).
    let remaining = deadline_ns.saturating_sub(monotonic_now_ns()?).max(1_000);
    let value = libc::itimerval {
        it_interval: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        it_value: libc::timeval {
            tv_sec: (remaining / 1_000_000_000) as libc::time_t,
            tv_usec: ((remaining % 1_000_000_000) / 1_000) as libc::suseconds_t,
        },
    };
    // SAFETY: programs this process's real-time timer.
    cvt(unsafe { libc::setitimer(libc::ITIMER_REAL, &value, ptr::null_mut()) })?;
    Ok(Deadline(()))
}

impl Deadline {
    /// Stops the timer and restores the default `SIGALRM` action.
    ///
    /// # Errors
    /// The timer or the action could not be reset.
    pub fn disarm(self) -> io::Result<()> {
        // SAFETY: a zero value disarms the timer.
        let zero: libc::itimerval = unsafe { mem::zeroed() };
        cvt(unsafe { libc::setitimer(libc::ITIMER_REAL, &zero, ptr::null_mut()) })?;
        let mut action: libc::sigaction = unsafe { mem::zeroed() };
        action.sa_sigaction = libc::SIG_DFL;
        cvt(unsafe { libc::sigaction(libc::SIGALRM, &action, ptr::null_mut()) })?;
        Ok(())
    }
}
