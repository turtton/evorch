//! Planned explicit shutdown, independent of Tokio through runtime destruction.
//! Code 74 does NOT certify cleanup/lease release. Child-process guarantees are
//! a separate follow-up: the expiry thread never locks or kills via a ledger.
#[cfg(target_os = "linux")]
use core_instance::handoff::ShutdownInbox;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    thread::{self, JoinHandle},
    time::Instant,
};
#[cfg(target_os = "linux")]
use std::{
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    sync::OnceLock,
    thread::Thread,
    time::Duration,
};
use tokio::runtime::Runtime;
mod state;
#[cfg(target_os = "linux")]
mod sys;
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod test_clock;
#[cfg(target_os = "linux")]
use state::kind_of;
use state::{COMPLETED, DORMANT, Deadline, EXPIRED, Kind, deadline_of};

const CAPTURE: u8 = 1;
const SIGNAL: u8 = 2;
/// The product's signal source is live: the watcher itself observes (without
/// consuming) a pending signal, even while lifecycle is stuck.
const MONITOR: u8 = 4;
const HOOK: u8 = 1;
const PUBLISHER: u8 = 2;
const LIFECYCLE: u8 = 4;
const WIRED: u8 = HOOK | PUBLISHER | LIFECYCLE;

#[derive(Clone)]
enum Clock {
    Real(Instant),
    #[cfg(all(test, target_os = "linux"))]
    Test(Arc<std::sync::atomic::AtomicU64>),
}
impl Clock {
    fn now(&self) -> u64 {
        match self {
            Self::Real(base) => base.elapsed().as_nanos().try_into().unwrap_or(u64::MAX),
            #[cfg(all(test, target_os = "linux"))]
            Self::Test(now) => now.load(Ordering::Acquire),
        }
    }
    /// The one value handed to both `poll` and `park_timeout`; -1 waits for a wake.
    fn timeout(&self, deadline: u64) -> i32 {
        #[cfg(all(test, target_os = "linux"))]
        if matches!(self, Self::Test(_)) {
            return -1;
        }
        deadline
            .saturating_sub(self.now())
            .div_ceil(1_000_000)
            .min(i32::MAX as u64) as i32
    }
}
struct Shared {
    deadline: Deadline,
    observations: AtomicU8,
    wiring: AtomicU8,
    clock: Clock,
    #[cfg(windows)]
    console: &'static super::signals::Console,
    #[cfg(target_os = "linux")]
    wake: UnixStream,
    #[cfg(target_os = "linux")]
    thread: OnceLock<Thread>,
    /// Observation only: reports each wait the watcher is about to enter.
    #[cfg(all(test, target_os = "linux"))]
    probe: Option<std::sync::mpsc::Sender<test_clock::WaitProbe>>,
}
impl Shared {
    fn signal(&self) {
        // One RMW modification order: the second event observes the first.
        let previous = self.observations.fetch_or(SIGNAL, Ordering::AcqRel);
        let now = self.clock.now();
        // Any real signal starts the ordinary budget; the capture that makes
        // it a planned shutdown can only shorten it. A repeat never extends.
        self.deadline.arm(now, Kind::Normal);
        if previous & CAPTURE != 0 {
            self.deadline.arm(now, Kind::Planned);
        }
    }
    fn notify(&self) {
        // Both waits, including capture-free ordinary shutdown, are covered.
        self.unpark();
        #[cfg(target_os = "linux")]
        sys::wake(self.wake.as_raw_fd());
    }
    fn unpark(&self) {
        #[cfg(windows)]
        self.console.wake();
        // Linux std's parker uses atomics/futex, not a mutex or fd I/O.
        #[cfg(target_os = "linux")]
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
    }
    /// Test observation of the wait the watcher is about to enter. It neither
    /// wakes the watcher nor moves a clock.
    #[cfg(all(test, target_os = "linux"))]
    fn report(&self, inbox: bool, deadline: Option<(u64, Kind)>, timeout_ms: i32) {
        if let Some(probe) = &self.probe {
            let _ = probe.send(test_clock::WaitProbe {
                inbox,
                deadline,
                timeout_ms,
            });
        }
    }
}

/// Ephemeral observation, never authority to capture, return to Running or exec.
#[derive(Clone)]
pub struct Observer(Arc<Shared>);
impl Observer {
    pub(crate) fn capture_started(&self) {
        let previous = self.0.observations.fetch_or(CAPTURE, Ordering::AcqRel);
        if previous & SIGNAL != 0 {
            self.0.deadline.arm(self.0.clock.now(), Kind::Planned);
        }
        // No fd I/O in the capture publication critical section. A watcher
        // that already saw the signal waits with park_timeout, so this unpark
        // makes it pick up the shortened deadline.
        self.0.unpark();
    }
    /// The product's signal source is live. From now on the watcher observes a
    /// pending signal itself, so the ordinary budget starts even when the
    /// lifecycle task is blocked and never reads it. Idempotent.
    ///
    /// Cold start enables this at entry, so a signal during a long boot also
    /// starts the clock: the budget left after the stop is accepted is then
    /// shorter (the 45/75 s clean-stop budgets are unchanged).
    pub fn watch_signals(&self) {
        self.0.observations.fetch_or(MONITOR, Ordering::AcqRel);
        self.0.notify();
    }
    /// The product has started tearing down. Starts the ordinary budget if no
    /// earlier deadline exists; never extends one and never fabricates a
    /// signal. Idempotent. Call it outside any lock whose holder must not do
    /// fd I/O.
    pub fn teardown_started(&self) {
        if self.0.deadline.arm(self.0.clock.now(), Kind::Normal) {
            self.0.notify();
        }
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn before_read(&self, inbox: RawFd) {
        if sys::pending(inbox) {
            self.0.signal();
            self.0.notify();
        }
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn read_pending<T>(
        &self,
        inbox: RawFd,
        read: impl FnOnce() -> io::Result<Vec<T>>,
    ) -> io::Result<Vec<T>> {
        self.before_read(inbox);
        let result = read();
        // A signal can arrive AFTER the nonconsuming poll and be consumed by
        // this read. Publish that authoritative observation as well. Repeated
        // publication uses the same AcqRel RMW and never renews the deadline.
        if matches!(&result, Ok(signals) if !signals.is_empty()) {
            self.0.signal();
            self.0.notify();
        }
        result
    }
    pub(crate) fn installed_hook(&self) {
        self.0.wiring.fetch_or(HOOK, Ordering::Release);
    }
    pub(crate) fn installed_publisher(&self) {
        self.0.wiring.fetch_or(PUBLISHER, Ordering::Release);
    }
    pub(crate) fn installed_lifecycle(&self) {
        self.0.wiring.fetch_or(LIFECYCLE, Ordering::Release);
    }
    pub(crate) fn validate_wiring(&self) -> io::Result<()> {
        if self.0.wiring.load(Ordering::Acquire) == WIRED {
            Ok(())
        } else {
            Err(io::Error::other(
                "planned shutdown watchdog wiring incomplete",
            ))
        }
    }
}
struct Watchdog {
    observer: Observer,
    handle: Option<JoinHandle<()>>,
}
impl Watchdog {
    #[cfg(target_os = "linux")]
    fn prepare(
        inbox: &impl AsRawFd,
        clock: Clock,
        #[cfg(all(test, target_os = "linux"))] probe: Option<
            std::sync::mpsc::Sender<test_clock::WaitProbe>,
        >,
    ) -> io::Result<Self> {
        // Before any new fd could reuse a closed stderr.
        let diagnostic = sys::Diagnostic::prepare();
        let inbox = sys::duplicate(inbox.as_raw_fd())?;
        let (control, wake) = sys::wake_pair()?;
        let shared = Arc::new(Shared {
            deadline: Deadline::new(),
            observations: AtomicU8::new(0),
            wiring: AtomicU8::new(0),
            clock,
            wake,
            thread: OnceLock::new(),
            #[cfg(all(test, target_os = "linux"))]
            probe,
        });
        let (setup, ready) = std::sync::mpsc::sync_channel(1);
        let worker = shared.clone();
        let handle = thread::Builder::new()
            .name("planned-shutdown".into())
            .spawn(move || {
                let _ = worker.thread.set(thread::current());
                let result = sys::prepare_thread_mask();
                let okay = result.is_ok();
                if setup.send(result).is_err() || !okay {
                    return;
                }
                watch(worker, inbox, control, diagnostic);
            })?;
        match ready.recv() {
            Ok(Ok(())) => Ok(Self {
                observer: Observer(shared),
                handle: Some(handle),
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            Err(_) => {
                let _ = handle.join();
                Err(io::Error::other("watchdog setup thread stopped"))
            }
        }
    }
    fn finish(&mut self) -> io::Result<()> {
        if self.handle.is_none() {
            return Ok(());
        }
        if !self
            .observer
            .0
            .deadline
            .complete(self.observer.0.clock.now())
        {
            self.observer.0.notify();
            // Due/Expired: do not return, unwind, Drop or exec. The watchdog
            // alone owns fixed diagnostic + _exit; park is not a busy loop.
            loop {
                thread::park();
            }
        }
        self.observer.0.notify();
        self.handle
            .take()
            .unwrap()
            .join()
            .map_err(|_| io::Error::other("shutdown watchdog panicked"))
    }
}
#[cfg(target_os = "linux")]
fn watch(shared: Arc<Shared>, inbox: OwnedFd, control: UnixStream, diagnostic: sys::Diagnostic) {
    let mut monitor = Some(inbox.as_raw_fd());
    loop {
        let state = shared.deadline.get();
        if state == COMPLETED {
            return;
        }
        if state == EXPIRED {
            // Only this thread stores Expired, and it terminates at once.
            diagnostic.terminate(Kind::Normal);
        }
        let observations = shared.observations.load(Ordering::Acquire);
        // Once a signal is known the unconsumed signalfd stays readable, so
        // polling it again would spin. The reader hooks and capture's unpark
        // wake the later waits instead.
        let inbox_fd = if observations & MONITOR != 0 && observations & SIGNAL == 0 {
            monitor
        } else {
            None
        };
        let armed = state != DORMANT;
        if armed {
            if shared.deadline.expire(state, shared.clock.now()) {
                diagnostic.terminate(kind_of(state));
            }
        } else if inbox_fd.is_none() {
            // park's token plus re-reading atomics on wake prevents lost wake.
            #[cfg(all(test, target_os = "linux"))]
            shared.report(false, None, -1);
            thread::park();
            continue;
        }
        let timeout = if armed {
            shared.clock.timeout(deadline_of(state))
        } else {
            -1
        };
        #[cfg(all(test, target_os = "linux"))]
        shared.report(
            inbox_fd.is_some(),
            armed.then(|| (deadline_of(state), kind_of(state))),
            timeout,
        );
        if inbox_fd.is_some() {
            let (pending, failed) = sys::wait(control.as_raw_fd(), inbox_fd, timeout);
            if pending {
                shared.signal();
            }
            if failed {
                monitor = None;
            }
        } else if let Ok(millis) = u64::try_from(timeout) {
            thread::park_timeout(Duration::from_millis(millis));
        } else {
            thread::park();
        }
    }
}

/// A setup error retains the not-yet-consumed planned boot context.
pub struct SetupFailure<C> {
    pub error: io::Error,
    pub context: C,
}
struct Lifetime {
    runtime: Option<Runtime>,
    watchdog: Watchdog,
}
impl Lifetime {
    fn finish(&mut self) -> io::Result<()> {
        // Last line of defence for every exit (return, error, unwind): the
        // ordinary budget is running before Runtime Drop, which joins
        // blocking tasks and may never return. No disarm before it completes.
        self.watchdog.observer.teardown_started();
        drop(self.runtime.take());
        self.watchdog.finish()
    }
}
impl Drop for Lifetime {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// Both product entries and composition tests use this exact outer lifetime.
#[cfg(target_os = "linux")]
pub fn run_with_runtime<C, T, E: From<io::Error>>(
    context: C,
    inbox: ShutdownInbox,
    entry: impl FnOnce(C, &Runtime, ShutdownInbox, Observer) -> Result<T, E>,
) -> Result<Result<T, E>, SetupFailure<C>> {
    run(
        context,
        inbox,
        Clock::Real(Instant::now()),
        #[cfg(all(test, target_os = "linux"))]
        None,
        entry,
    )
}
#[cfg(target_os = "linux")]
fn run<I: AsRawFd, C, T, E: From<io::Error>>(
    context: C,
    inbox: I,
    clock: Clock,
    #[cfg(all(test, target_os = "linux"))] probe: Option<
        std::sync::mpsc::Sender<test_clock::WaitProbe>,
    >,
    entry: impl FnOnce(C, &Runtime, I, Observer) -> Result<T, E>,
) -> Result<Result<T, E>, SetupFailure<C>> {
    let watchdog = match Watchdog::prepare(
        &inbox,
        clock,
        #[cfg(all(test, target_os = "linux"))]
        probe,
    ) {
        Ok(watchdog) => watchdog,
        Err(error) => return Err(SetupFailure { error, context }),
    };
    drive(context, watchdog, inbox, entry)
}

#[cfg(windows)]
pub fn run_with_runtime<C, T, E: From<io::Error>>(
    context: C,
    entry: impl FnOnce(C, &Runtime, Observer) -> Result<T, E>,
) -> Result<Result<T, E>, SetupFailure<C>> {
    let watchdog = match prepare_console() {
        Ok(watchdog) => watchdog,
        Err(error) => return Err(SetupFailure { error, context }),
    };
    drive(context, watchdog, (), |context, runtime, (), observer| {
        entry(context, runtime, observer)
    })
}

fn drive<C, T, I, E: From<io::Error>>(
    context: C,
    mut watchdog: Watchdog,
    inbox: I,
    entry: impl FnOnce(C, &Runtime, I, Observer) -> Result<T, E>,
) -> Result<Result<T, E>, SetupFailure<C>> {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = watchdog.finish();
            return Err(SetupFailure { error, context });
        }
    };
    let mut lifetime = Lifetime {
        runtime: Some(runtime),
        watchdog,
    };
    let observer = lifetime.watchdog.observer.clone();
    let result = entry(
        context,
        lifetime.runtime.as_ref().unwrap(),
        inbox,
        observer.clone(),
    );
    let wiring = if result.is_ok() {
        observer.validate_wiring()
    } else {
        Ok(())
    };
    let finish = lifetime.finish();
    // A receipt error must never overwrite the original error or exit code.
    Ok(result.and_then(|value| {
        wiring?;
        finish?;
        Ok(value)
    }))
}

#[cfg(windows)]
fn prepare_console() -> io::Result<Watchdog> {
    let shared = Arc::new(Shared {
        clock: Clock::Real(Instant::now()),
        deadline: Deadline::new(),
        observations: AtomicU8::new(0),
        wiring: AtomicU8::new(0),
        console: super::signals::Console::install()?,
    });
    let worker = shared.clone();
    let handle = thread::Builder::new()
        .name("core-shutdown".into())
        .spawn(move || {
            let mut seen = 0;
            loop {
                let state = worker.deadline.get();
                if state == COMPLETED {
                    worker.console.complete();
                    return;
                }
                if state == EXPIRED || worker.deadline.expire(state, worker.clock.now()) {
                    terminate();
                }
                let receipts = worker.console.receipts();
                if receipts != seen {
                    seen = receipts;
                    worker.signal();
                    worker.console.publish();
                    continue;
                }
                let timeout = if state == DORMANT {
                    -1
                } else {
                    worker.clock.timeout(deadline_of(state))
                };
                if !worker.console.wait(timeout) {
                    terminate();
                }
            }
        })?;
    Ok(Watchdog {
        observer: Observer(shared),
        handle: Some(handle),
    })
}

#[cfg(windows)]
fn terminate() -> ! {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    // SAFETY: the process failed to reach a confirmed shutdown. Do not
    // unwind into a blocked runtime, flush a stream or acquire a lock.
    unsafe {
        TerminateProcess(GetCurrentProcess(), 74);
    }
    std::process::abort()
}
