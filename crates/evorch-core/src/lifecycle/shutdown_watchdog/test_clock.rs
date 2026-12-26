//! Crate-private, cfg(test)-only seam. Called only by restart's dedicated tests.
//! Synthetic fd/observations below are unit tests, NOT production-composition
//! evidence. In particular they do not fabricate a ShutdownInbox/private token.
use super::state::{deadline_of, kind_of};
use super::*;
use std::os::fd::RawFd;
use std::sync::{
    atomic::AtomicU64,
    mpsc::{Receiver, Sender},
};

pub(crate) const DORMANT_STATE: u64 = DORMANT;
pub(crate) const COMPLETED_STATE: u64 = COMPLETED;
pub(crate) const EXPIRED_STATE: u64 = EXPIRED;
pub(crate) use super::state::Kind;
pub(crate) const NORMAL_NS: u64 = super::state::NORMAL_BUDGET_NS;
pub(crate) const PLANNED_NS: u64 = super::state::PLANNED_BUDGET_NS;

/// What the watcher is about to wait on, reported just before it waits.
/// Observation only: it never wakes the watcher or moves a clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WaitProbe {
    /// The (unconsumed) inbox is part of the wait.
    pub(crate) inbox: bool,
    /// The absolute deadline bounding the wait, and its kind.
    pub(crate) deadline: Option<(u64, Kind)>,
    /// The exact timeout handed to the OS (`-1`: until woken).
    pub(crate) timeout_ms: i32,
}
/// A packed state word as (deadline ns, kind).
pub(crate) fn parts(state: u64) -> (u64, Kind) {
    (deadline_of(state), kind_of(state))
}
pub(crate) fn probe() -> (Sender<WaitProbe>, Receiver<WaitProbe>) {
    std::sync::mpsc::channel()
}

#[derive(Clone, Default)]
pub(crate) struct TestClock(Arc<AtomicU64>, Option<Sender<WaitProbe>>);
impl TestClock {
    /// Reports every watcher wait through `sender`.
    pub(crate) fn with_probe(sender: Sender<WaitProbe>) -> Self {
        Self(Arc::default(), Some(sender))
    }
    pub(crate) fn advance_to(&self, now: u64, observer: &Observer) {
        assert!(now >= self.0.load(Ordering::Acquire));
        self.0.store(now, Ordering::Release);
        observer.0.notify();
    }
    pub(crate) fn run_with_inbox<C, T>(
        &self,
        context: C,
        inbox: ShutdownInbox,
        entry: impl FnOnce(C, &Runtime, ShutdownInbox, Observer) -> io::Result<T>,
    ) -> Result<io::Result<T>, SetupFailure<C>> {
        super::run(
            context,
            inbox,
            Clock::Test(self.0.clone()),
            self.1.clone(),
            entry,
        )
    }
    pub(crate) fn run_invalid_inbox<C>(
        &self,
        context: C,
    ) -> Result<io::Result<()>, SetupFailure<C>> {
        struct Invalid;
        impl AsRawFd for Invalid {
            fn as_raw_fd(&self) -> RawFd {
                -1
            }
        }
        super::run(
            context,
            Invalid,
            Clock::Test(self.0.clone()),
            None,
            |_, _, _, _| panic!("entry must not run when mandatory descriptor preparation fails"),
        )
    }
    pub(crate) fn observer(&self) -> Observer {
        let (_reader, wake) = sys::wake_pair().unwrap();
        Observer(Arc::new(Shared {
            deadline: Deadline::new(),
            observations: AtomicU8::new(0),
            wiring: AtomicU8::new(0),
            clock: Clock::Test(self.0.clone()),
            wake,
            thread: OnceLock::new(),
            probe: self.1.clone(),
        }))
    }
    pub(crate) fn run<C, T>(
        &self,
        context: C,
        entry: impl FnOnce(C, &Runtime, Observer) -> io::Result<T>,
    ) -> Result<io::Result<T>, SetupFailure<C>> {
        // No process-directed signal/exec is used in these synthetic units.
        // Only the test thread and its newly created descendants need this mask.
        sys::block_test_signals().unwrap();
        let (inbox, _peer) = sys::wake_pair().unwrap();
        self.run_with_peer(context, inbox, entry)
    }
    /// `run` over a caller-owned synthetic inbox, so a test can make it readable.
    pub(crate) fn run_with_peer<C, T>(
        &self,
        context: C,
        inbox: UnixStream,
        entry: impl FnOnce(C, &Runtime, Observer) -> io::Result<T>,
    ) -> Result<io::Result<T>, SetupFailure<C>> {
        sys::block_test_signals().unwrap();
        super::run(
            context,
            inbox,
            Clock::Test(self.0.clone()),
            self.1.clone(),
            |context, runtime, _inbox, observer| entry(context, runtime, observer),
        )
    }
}
/// The same entry with the real monotonic clock, in-process, to see the
/// arguments the watcher really hands the OS.
pub(crate) fn run_real_clock<C, T>(
    sender: Sender<WaitProbe>,
    context: C,
    entry: impl FnOnce(C, &Runtime, Observer) -> io::Result<T>,
) -> Result<io::Result<T>, SetupFailure<C>> {
    sys::block_test_signals().unwrap();
    let (inbox, _peer) = sys::wake_pair().unwrap();
    super::run(
        context,
        inbox,
        Clock::Real(Instant::now()),
        Some(sender),
        |context, runtime, _inbox, observer| entry(context, runtime, observer),
    )
}
pub(crate) fn signal(observer: &Observer) {
    observer.0.signal();
    observer.0.notify();
}
pub(crate) fn deadline(observer: &Observer) -> u64 {
    observer.0.deadline.get()
}
pub(crate) struct Decision(Deadline);
impl Decision {
    pub(crate) fn new() -> Self {
        Self(Deadline::new())
    }
    pub(crate) fn arm(&self, now: u64, kind: Kind) -> bool {
        self.0.arm(now, kind)
    }
    pub(crate) fn get(&self) -> u64 {
        self.0.get()
    }
    pub(crate) fn complete(&self, now: u64) -> bool {
        self.0.complete(now)
    }
    pub(crate) fn expire(&self, now: u64) -> bool {
        self.0.expire(self.0.get(), now)
    }
}

pub(crate) fn wire(observer: &Observer) {
    observer.installed_hook();
    observer.installed_publisher();
    observer.installed_lifecycle();
}
pub(crate) fn poll_unit(fd: RawFd) -> (bool, bool, bool) {
    let (control, _peer) = sys::wake_pair().unwrap();
    let (pending, failed) = sys::wait(control.as_raw_fd(), Some(fd), 0);
    (sys::pending(fd), pending, failed)
}
