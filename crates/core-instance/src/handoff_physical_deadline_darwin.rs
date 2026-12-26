//! Kernel deadline for the single-threaded physical-Adopt interval on aarch64-darwin: the
//! `setitimer` deadline of `platform::darwin::deadline` (macOS has no `timer_create`).
use super::{BootDeadline, BootFailure, BootWatchdog, invalid};
use crate::platform::darwin::deadline;
use std::{io, marker::PhantomData, rc::Rc, sync::Arc};

/// Dropping this value deliberately leaves the deadline armed. Only transfer to a watchdog for
/// the *same sealed deadline* may cancel it.
#[must_use]
pub struct PhysicalAdoptDeadline {
    armed: deadline::Deadline,
    deadline: BootDeadline,
    _entry_thread: PhantomData<Rc<()>>,
}

impl PhysicalAdoptDeadline {
    /// Call before physical Adopt, while entry is still single-threaded. The ticket deadline is
    /// absolute (`CLOCK_UPTIME_RAW` here), never now + another 120s.
    pub fn start(deadline: BootDeadline) -> io::Result<Self> {
        deadline.validate()?;
        let armed = deadline::arm(deadline.deadline_ns(), BootFailure::BeforeAdopt.exit_code())?;
        Ok(Self {
            armed,
            deadline,
            _entry_thread: PhantomData,
        })
    }

    /// The sealed deadline this timer enforces.
    pub fn deadline(&self) -> BootDeadline {
        self.deadline
    }

    /// The watchdog's monitor starts first, with `SIGALRM` blocked, so the sealed deadline is
    /// enforced without a gap and the alarm stays on this thread; only then is the timer
    /// disarmed, and the sealed deadline is checked once more, since a late alarm of the
    /// cancelled timer is ignored.
    pub fn into_watchdog(self, instance: Arc<crate::Instance>) -> io::Result<BootWatchdog> {
        self.into_watchdog_with_clock(instance, Arc::new(super::monotonic_ns))
    }

    fn into_watchdog_with_clock(
        self,
        instance: Arc<crate::Instance>,
        now: Arc<dyn Fn() -> io::Result<u64> + Send + Sync>,
    ) -> io::Result<BootWatchdog> {
        let watchdog = deadline::with_alarm_blocked(|| {
            BootWatchdog::start_prepared(instance, self.deadline, now.clone(), None)
        })??;
        if self.deadline != watchdog.deadline {
            return Err(invalid());
        }
        if self.armed.disarm().is_err()
            || now().map_or(true, |now| now >= self.deadline.deadline_ns())
        {
            // SAFETY: _exit without cleanup, as when the deadline itself expires.
            unsafe { libc::_exit(BootFailure::BeforeAdopt.exit_code()) }
        }
        Ok(watchdog)
    }

    /// Inject monotonic-clock advancement in the physical-stage subprocess fixture: at the
    /// original deadline, expire the real kernel timer instead of sending `SIGALRM` or waiting
    /// for wall time. It cannot change or extend the stored sealed deadline.
    #[cfg(feature = "recovery-test-support")]
    pub fn advance_clock_for_test(&self, now_ns: u64) -> io::Result<()> {
        if now_ns >= self.deadline.deadline_ns() {
            // Armed again for a deadline already passed: it fires at once.
            let _ = deadline::arm(0, BootFailure::BeforeAdopt.exit_code())?;
        }
        Ok(())
    }
}
