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
//! The reader is not stopped here: stopping it under the final fence belongs to the planned
//! exec, which aarch64-darwin does not run yet (ADR 0054 plan step 5).
use core_instance::platform::darwin::signals::{self as platform, SignalObserver, SignalReader};
use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd, RawFd},
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};
use tokio::io::unix::AsyncFd;

/// The shutdown signals blocked at entry, and the watchdog's kqueue registered there.
pub struct BlockedShutdownSignals {
    watchdog: Mutex<Option<SignalObserver>>,
}

impl BlockedShutdownSignals {
    /// Blocks `SIGINT`, `SIGTERM` and the reader's stop signal and registers the watchdog's
    /// kqueue. Call first in `main`, while the process is single-threaded (checked).
    ///
    /// # Errors
    /// The process already has another thread, or the mask or the kqueue could not be set up.
    pub fn at_entry() -> io::Result<Self> {
        platform::block_at_entry()?;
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
            watchdog: Mutex::new(Some(watchdog)),
        })
    }

    /// Starts the `sigwait` reader. The watchdog's kqueue goes with it, once.
    ///
    /// # Errors
    /// The inbox was already taken, or the reader could not start.
    pub fn inbox(&self) -> io::Result<ShutdownInbox> {
        let watchdog = self
            .watchdog
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::other("the shutdown inbox was already taken"))?;
        let reader = SignalReader::start()?;
        set_nonblocking(reader.as_fd())?;
        Ok(ShutdownInbox {
            reader: Pipe(reader),
            watchdog,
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

/// The reader and the watchdog's kqueue, handed from entry to the watchdog and the lifecycle.
pub struct ShutdownInbox {
    reader: Pipe,
    watchdog: SignalObserver,
}

impl ShutdownInbox {
    /// The kqueue the watchdog polls: readable once a shutdown signal was delivered.
    pub(super) fn watched(&self) -> BorrowedFd<'_> {
        self.watchdog.as_fd()
    }
}

struct Pipe(SignalReader);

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
    inbox: AsyncFd<Pipe>,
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
        Ok(Self(Arc::new(Mutex::new(Reader {
            watchdog: None,
            inbox: AsyncFd::new(inbox.reader)?,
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
}
