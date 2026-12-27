//! The physical-adopt deadline on macOS (ADR 0054 D1 table, "Physical-adopt deadline"):
//! `setitimer(ITIMER_REAL)` with a `SIGALRM` handler that `_exit`s. macOS has neither POSIX
//! timers (`timer_create`) nor `sigtimedwait`.
//!
//! `SIGALRM` is process-directed. The process is single-threaded while the deadline is armed;
//! the watchdog that takes over is created with `SIGALRM` blocked ([`with_alarm_blocked`]), so
//! delivery stays on the entry thread.
//!
//! A cancelled `ITIMER_REAL` can still send one last `SIGALRM` from a callback already running
//! in the kernel. The handler therefore stays installed after [`Deadline::disarm`] and ignores
//! that late signal instead of the default action ending the process; an exec resets it.
//!
//! The ticket's deadline uses `CLOCK_UPTIME_RAW`, the clock `ITIMER_REAL` runs on: both pause
//! while the system sleeps, as Linux `CLOCK_MONOTONIC` excludes suspend. Darwin's
//! `CLOCK_MONOTONIC` advances during sleep, so a timer converted from it once would outlast an
//! expired ticket after a wake.
use super::cvt;
use std::{
    io, mem, ptr,
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
};

static EXIT_CODE: AtomicI32 = AtomicI32::new(1);
static DISARMED: AtomicBool = AtomicBool::new(false);

extern "C" fn expired(_: libc::c_int) {
    if DISARMED.load(Ordering::SeqCst) {
        return;
    }
    // SAFETY: an atomic load and _exit are async-signal-safe. No cleanup may run: it could
    // release the inherited lifetime lock's description to an unrelated process.
    unsafe { libc::_exit(EXIT_CODE.load(Ordering::SeqCst)) }
}

/// The current `CLOCK_UPTIME_RAW` time in nanoseconds, the clock of the ticket's deadline.
///
/// # Errors
/// The clock could not be read.
pub fn monotonic_now_ns() -> io::Result<u64> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes the local timespec.
    cvt(unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut now) })?;
    Ok(now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64)
}

/// The armed deadline. Disarm it once adoption completed.
#[derive(Debug)]
pub struct Deadline(());

/// Arms a one-shot timer that ends the process with `exit_code` at the absolute
/// [`monotonic_now_ns`] time `deadline_ns` (never "now plus a fresh budget"). A deadline already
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
    DISARMED.store(false, Ordering::SeqCst);
    // SAFETY: installs an async-signal-safe handler for SIGALRM. SA_RESTART: a late signal
    // after the disarm must not interrupt another thread's system call.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = expired as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    unsafe { libc::sigemptyset(&mut action.sa_mask) };
    cvt(unsafe { libc::sigaction(libc::SIGALRM, &action, ptr::null_mut()) })?;
    unblock_alarm()?;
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
    /// Stops the timer. The handler stays installed and ignores a late `SIGALRM` from then on;
    /// the caller has already handed the deadline to a monitor and checks it once more.
    ///
    /// # Errors
    /// The timer could not be stopped.
    pub fn disarm(self) -> io::Result<()> {
        DISARMED.store(true, Ordering::SeqCst);
        // SAFETY: a zero value disarms the timer.
        let zero: libc::itimerval = unsafe { mem::zeroed() };
        cvt(unsafe { libc::setitimer(libc::ITIMER_REAL, &zero, ptr::null_mut()) })?;
        Ok(())
    }
}

/// Runs `spawn` with `SIGALRM` blocked on the calling thread, so a thread it creates starts with
/// `SIGALRM` blocked. An alarm due meanwhile stays pending and reaches the calling thread (and
/// its handler) once it is unblocked again on return.
///
/// # Errors
/// The mask could not be changed; `spawn` did not run.
pub fn with_alarm_blocked<T>(spawn: impl FnOnce() -> T) -> io::Result<T> {
    let alarm = alarm_set();
    // SAFETY: changes the calling thread's mask for SIGALRM only.
    super::cvt_code(unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &alarm, ptr::null_mut()) })?;
    let result = spawn();
    unblock_alarm()?;
    Ok(result)
}

fn alarm_set() -> libc::sigset_t {
    // SAFETY: initialises a local signal set.
    let mut alarm: libc::sigset_t = unsafe { mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut alarm);
        libc::sigaddset(&mut alarm, libc::SIGALRM);
    }
    alarm
}

fn unblock_alarm() -> io::Result<()> {
    let alarm = alarm_set();
    // SAFETY: changes the calling thread's mask for SIGALRM only.
    super::cvt_code(unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &alarm, ptr::null_mut()) })?;
    Ok(())
}
