//! The operator signal inbox on aarch64-darwin (ADR 0054 D1 item 4, D2), in place of the Linux
//! `signalfd`. The entry blocks the shutdown signals and registers the watchdog's own kqueue
//! while the process is single-threaded ([`BlockedShutdownSignals::at_entry`]); the `sigwait`
//! reader thread starts later ([`BlockedShutdownSignals::inbox`]) and forwards each signal it
//! takes to a pipe that this module reads through Tokio, as one `AsyncFd` reader with no detached
//! task, like the Linux reader.
//!
//! A forwarded signal read from the pipe is **consumed**: it latches the shutdown request and
//! counts as a receipt. The watchdog never reads the pipe; it observes deliveries through its
//! kqueue, so a signal starts the shutdown budget even while the lifecycle is stuck.
//!
//! The planned exec stops the reader under the final fence ([`OperatorSignals::stop`]): the
//! reader's pipe is drained into the latch, and the final check reads **its own** kqueue,
//! registered at entry next to the watchdog's, since reading an `EVFILT_SIGNAL` registration
//! resets its count. A delivered count above the consumed count forbids the exec. A planned
//! successor's boot watchdog has a third registration of its own.
use core_instance::platform::darwin::signals::{
    self as platform, Counts, SignalObserver, SignalReader,
};
use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd, RawFd},
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};
use tokio::io::unix::AsyncFd;

/// The shutdown signals blocked at entry, and the observers' kqueues registered there.
pub struct BlockedShutdownSignals {
    entry: core_instance::handoff::BlockedShutdownSignals,
    observers: Mutex<Vec<Observers>>,
    inboxes: usize,
}

struct Observers {
    watchdog: SignalObserver,
    final_check: SignalObserver,
    boot: SignalObserver,
}

impl Observers {
    fn at_entry() -> io::Result<Self> {
        let mut watchdog = SignalObserver::at_entry()?;
        // The kqueue does not report a signal already pending when it was registered; the
        // observer's entry check counted it. A user event makes that delivery visible to the
        // watchdog's poll as well, so a signal sent before entry starts the budget too.
        let delivered = watchdog.delivered()?;
        if platform::SHUTDOWN_SIGNALS
            .into_iter()
            .any(|signal| delivered.of(signal) > 0)
        {
            seed(watchdog.as_fd())?;
        }
        Ok(Self {
            watchdog,
            final_check: SignalObserver::at_entry()?,
            boot: SignalObserver::at_entry()?,
        })
    }
}

impl BlockedShutdownSignals {
    /// Blocks `SIGINT`, `SIGTERM` and the reader's stop signal and registers the watchdog's
    /// kqueue. Call first in `main`, while the process is single-threaded (checked).
    ///
    /// # Errors
    /// The process already has another thread, or the mask or the kqueue could not be set up.
    pub fn at_entry() -> io::Result<Self> {
        Self::at_entry_with_inboxes(1)
    }

    /// [`Self::at_entry`] with the observers of `inboxes` inboxes, for a test process that
    /// composes several cores in turn. The product takes one inbox.
    ///
    /// # Errors
    /// As [`Self::at_entry`].
    #[doc(hidden)]
    pub fn at_entry_with_inboxes(inboxes: usize) -> io::Result<Self> {
        let entry = core_instance::handoff::BlockedShutdownSignals::at_entry()?;
        let mut observers = Vec::with_capacity(inboxes);
        for _ in 0..inboxes {
            observers.push(Observers::at_entry()?);
        }
        observers.reverse();
        Ok(Self {
            entry,
            observers: Mutex::new(observers),
            inboxes,
        })
    }

    /// The entry policy the planned exec checks and passes to the successor.
    pub fn exec_policy(&self) -> &core_instance::handoff::BlockedShutdownSignals {
        &self.entry
    }

    /// Starts the `sigwait` reader. The watchdog's kqueue goes with it, once.
    ///
    /// # Errors
    /// The inbox was already taken, or the reader could not start.
    pub fn inbox(&self) -> io::Result<ShutdownInbox> {
        let mut observers = self.observers.lock().unwrap();
        let first = observers.len() == self.inboxes;
        let Observers {
            mut watchdog,
            mut final_check,
            mut boot,
        } = observers
            .pop()
            .ok_or_else(|| io::Error::other("the shutdown inbox was already taken"))?;
        drop(observers);
        if !first {
            // A later test inbox: its kqueues also counted the signals an earlier inbox of this
            // process consumed, so each count restarts at this inbox's start.
            watchdog.restart_count()?;
            final_check.restart_count()?;
            boot.restart_count()?;
        }
        Ok(ShutdownInbox {
            reader: Mutex::new(Some(Pipe::start()?)),
            watchdog,
            final_check,
            boot: Mutex::new(Some(boot)),
        })
    }
}

fn seed(queue: BorrowedFd<'_>) -> io::Result<()> {
    let event = libc::kevent {
        ident: 0,
        filter: libc::EVFILT_USER,
        flags: libc::EV_ADD | libc::EV_ENABLE,
        fflags: libc::NOTE_TRIGGER,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: registers one change on an owned kqueue; no events are returned.
    let result = unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            &event,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: reads and sets the status flags of the reader pipe's own read end; the write end
    // the reader thread holds is a separate description.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The reader and the observers' kqueues, handed from entry to the watchdogs and the lifecycle.
pub struct ShutdownInbox {
    reader: Mutex<Option<Pipe>>,
    watchdog: SignalObserver,
    final_check: SignalObserver,
    boot: Mutex<Option<SignalObserver>>,
}

impl ShutdownInbox {
    /// The kqueue the watchdog polls: readable once a shutdown signal was delivered.
    pub(super) fn watched(&self) -> BorrowedFd<'_> {
        self.watchdog.as_fd()
    }

    /// The planned successor's boot watchdog observer, taken once.
    ///
    /// # Errors
    /// It was already taken.
    pub fn take_boot_observer(&self) -> io::Result<SignalObserver> {
        self.boot
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::other("the boot observer was already taken"))
    }

    /// Every forwarded signal not read yet, before Ready (the lifecycle's reader does not run
    /// yet). Empty when none is waiting.
    ///
    /// # Errors
    /// The reader was already transferred, stopped, or its pipe could not be read.
    pub fn read_pending(&self) -> io::Result<Vec<libc::c_int>> {
        let mut reader = self.reader.lock().unwrap();
        let pipe = reader
            .as_mut()
            .ok_or_else(|| io::Error::other("the signal reader was transferred"))?;
        match pipe.read_pending() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(Vec::new()),
            result => result,
        }
    }
}

struct Pipe(SignalReader);

impl Pipe {
    fn start() -> io::Result<Self> {
        let reader = SignalReader::start()?;
        set_nonblocking(reader.as_fd())?;
        Ok(Self(reader))
    }
}

impl AsRawFd for Pipe {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_fd().as_raw_fd()
    }
}

impl Pipe {
    /// Every signal forwarded and not read yet. An empty batch is `WouldBlock`; an end of file
    /// (the reader thread ended) is an error, since nothing stops the reader here.
    fn read_pending(&mut self) -> io::Result<Vec<libc::c_int>> {
        let mut signals = Vec::new();
        loop {
            match self.0.recv() {
                Ok(Some(signal)) => signals.push(signal),
                Ok(None) if signals.is_empty() => {
                    return Err(io::Error::other("the signal reader stopped"));
                }
                Ok(None) => return Ok(signals),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return if signals.is_empty() {
                        Err(error)
                    } else {
                        Ok(signals)
                    };
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[derive(Clone)]
pub struct OperatorSignals(Arc<Mutex<Reader>>);
struct Reader {
    watchdog: Option<super::shutdown_watchdog::Observer>,
    inbox: Option<AsyncFd<Pipe>>,
    final_check: SignalObserver,
    shutdown: bool,
    receipts: u64,
    read_failed: bool,
    wake: Option<Waker>,
}

impl OperatorSignals {
    /// Starts the reader of the entry's mask without a watchdog. The product hands the inbox to
    /// the watchdog first and then uses [`Self::from_inbox`].
    ///
    /// # Errors
    /// The inbox was already taken, or the reader could not start.
    pub fn new(mask: &BlockedShutdownSignals) -> io::Result<Self> {
        Self::from_inbox(mask.inbox()?)
    }
    /// Takes the entry's inbox after the watchdog has duplicated its kqueue.
    ///
    /// # Errors
    /// The pipe could not be registered with the Tokio reactor.
    pub fn from_inbox(inbox: ShutdownInbox) -> io::Result<Self> {
        let pipe = inbox
            .reader
            .into_inner()
            .unwrap()
            .ok_or_else(|| io::Error::other("the signal reader was transferred"))?;
        Ok(Self(Arc::new(Mutex::new(Reader {
            watchdog: None,
            inbox: Some(AsyncFd::new(pipe)?),
            final_check: inbox.final_check,
            shutdown: false,
            receipts: 0,
            read_failed: false,
            wake: None,
        }))))
    }

    pub(crate) fn set_shutdown_watchdog(
        &self,
        observer: super::shutdown_watchdog::Observer,
    ) -> io::Result<()> {
        let mut state = self.0.lock().unwrap();
        if state.watchdog.is_some() {
            return Err(io::Error::other("signal watchdog already installed"));
        }
        observer.installed_hook();
        state.watchdog = Some(observer);
        Ok(())
    }

    pub async fn received(&mut self) {
        let _ = self.wait_for_shutdown_or_signal(None).await;
    }

    /// The sequence advances only on an actual read of a forwarded signal.
    pub(super) async fn next_receipt(&mut self, after: u64) -> Option<u64> {
        self.wait_for_shutdown_or_signal(Some(after)).await
    }

    async fn wait_for_shutdown_or_signal(&mut self, after: Option<u64>) -> Option<u64> {
        std::future::poll_fn(|cx| {
            loop {
                let mut state = self.0.lock().unwrap();
                if after.is_some_and(|after| state.receipts > after) {
                    return Poll::Ready(Some(state.receipts));
                }
                if state.read_failed || (state.shutdown && after.is_none()) {
                    return Poll::Ready(None);
                }
                state.wake = Some(cx.waker().clone());
                let Reader {
                    inbox,
                    shutdown,
                    receipts,
                    read_failed,
                    watchdog,
                    ..
                } = &mut *state;
                let Some(inbox) = inbox.as_mut() else {
                    return Poll::Pending;
                };
                let mut ready = match inbox.poll_read_ready_mut(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(_)) => {
                        *shutdown = true;
                        *read_failed = true;
                        return Poll::Ready(None);
                    }
                    Poll::Ready(Ok(ready)) => ready,
                };
                let previously_latched = std::mem::replace(shutdown, true);
                let result = ready.try_io(|pipe| match watchdog {
                    Some(observer) => observer.read_pending(|| pipe.get_mut().read_pending()),
                    None => pipe.get_mut().read_pending(),
                });
                drop(ready);
                match result {
                    Err(_) => *shutdown = previously_latched,
                    Ok(Ok(signals)) => {
                        *receipts = receipts.saturating_add(signals.len() as u64);
                        return Poll::Ready(Some(*receipts));
                    }
                    Ok(Err(_)) => {
                        *read_failed = true;
                        return Poll::Ready(None);
                    }
                }
            }
        })
        .await
    }

    pub(crate) fn receipts(&self) -> u64 {
        self.0.lock().unwrap().receipts
    }

    /// Stops the reader under the final fence and drains its pipe into the latch: a signal the
    /// reader took but the lifecycle had not read yet is latched as a shutdown request, never
    /// dropped. A shutdown signal that arrives later stays pending (counted by the final check's
    /// kqueue, never consumed) and survives the exec.
    ///
    /// # Errors
    /// The reader was already stopped, or it could not be stopped.
    pub fn stop(&self) -> io::Result<StoppedSignals> {
        let mut state = self.0.lock().unwrap();
        let pipe = state
            .inbox
            .take()
            .ok_or_else(|| io::Error::other("signal reader already transferred"))?
            .into_inner();
        let (latched, consumed) = match pipe.0.stop() {
            Ok(stopped) => stopped,
            Err(error) => {
                state.shutdown = true;
                state.read_failed = true;
                return Err(error);
            }
        };
        if !latched.is_empty() {
            state.shutdown = true;
            state.receipts = state.receipts.saturating_add(latched.len() as u64);
            if let Some(watchdog) = &state.watchdog {
                let _ = watchdog.read_pending(|| Ok(latched));
            }
            if let Some(wake) = state.wake.take() {
                wake.wake();
            }
        }
        Ok(StoppedSignals {
            owner: self.clone(),
            consumed,
        })
    }
}

/// The stopped reader's consumed counts. Drop starts a new reader, so shutdown handling resumes
/// after a failed or refused exec, also for a signal that arrived while it was stopped.
pub struct StoppedSignals {
    owner: OperatorSignals,
    consumed: Counts,
}

impl StoppedSignals {
    /// No allocation, logging or signal consumption inside the final latch.
    pub(crate) fn exec_pending(&self) -> io::Result<bool> {
        let mut state = self.owner.0.lock().unwrap();
        if state.shutdown {
            return Ok(true);
        }
        state.final_check.any_unconsumed(&self.consumed)
    }

    /// Nonblocking; also covers a shutdown consumed before the stop.
    ///
    /// # Errors
    /// A shutdown was requested or a signal is unconsumed (the exec is prohibited), or the
    /// final check's kqueue could not be read.
    pub fn check_pending(&self) -> io::Result<()> {
        let mut state = self.owner.0.lock().unwrap();
        let unconsumed = state.final_check.any_unconsumed(&self.consumed);
        if matches!(unconsumed, Ok(true) | Err(_)) {
            state.shutdown = true;
            if unconsumed.is_err() {
                state.read_failed = true;
            }
            if let Some(wake) = state.wake.take() {
                wake.wake();
            }
        }
        unconsumed?;
        if state.shutdown {
            Err(io::Error::other("shutdown requested; exec prohibited"))
        } else {
            Ok(())
        }
    }
}

impl Drop for StoppedSignals {
    fn drop(&mut self) {
        let mut state = self.owner.0.lock().unwrap();
        debug_assert!(state.inbox.is_none());
        match Pipe::start().and_then(AsyncFd::new) {
            Ok(inbox) => state.inbox = Some(inbox),
            Err(_) => {
                state.shutdown = true;
                state.read_failed = true;
            }
        }
        if let Some(wake) = state.wake.take() {
            wake.wake();
        }
    }
}

#[cfg(test)]
impl OperatorSignals {
    /// The read end of the reader's pipe: readable once the reader forwarded a signal.
    fn forwarded(&self) -> RawFd {
        self.0
            .lock()
            .unwrap()
            .inbox
            .as_ref()
            .unwrap()
            .get_ref()
            .as_raw_fd()
    }
}

#[cfg(test)]
#[path = "darwin_race_tests.rs"]
mod race_tests;
