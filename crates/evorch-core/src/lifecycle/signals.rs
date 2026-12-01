//! One AsyncFd reader, no detached signal task. Each poll is synchronous.
//! stop() joins its read critical section using the same mutex and transfers
//! the only reader to an opaque receipt (no task/is_finished pseudo-receipt).
use core_instance::handoff::{BlockedShutdownSignals, ShutdownInbox};
use std::{
    io,
    os::fd::AsRawFd,
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};
use tokio::io::unix::AsyncFd;

#[derive(Clone)]
pub struct OperatorSignals(Arc<Mutex<Reader>>);
struct Reader {
    watchdog: Option<super::shutdown_watchdog::Observer>,
    inbox: Option<AsyncFd<ShutdownInbox>>,
    shutdown: bool,
    receipts: u64,
    read_failed: bool,
    wake: Option<Waker>,
}
/// Exclusive stopped-reader ownership. Drop restores shutdown handling even
/// after an error/panic and for signals arriving while the reader was stopped.
pub struct StoppedSignals {
    owner: OperatorSignals,
    inbox: Option<AsyncFd<ShutdownInbox>>,
}
impl OperatorSignals {
    /// Install the mask before threads. In a successor, create this only AFTER
    /// inherited-FD inspection. No handler or second signalfd is installed.
    pub fn new(mask: &BlockedShutdownSignals) -> io::Result<Self> {
        Self::from_inbox(mask.inbox()?)
    }
    /// Transfer the bootstrap inbox after its watchdog has stopped.
    pub fn from_inbox(inbox: ShutdownInbox) -> io::Result<Self> {
        Ok(Self(Arc::new(Mutex::new(Reader {
            watchdog: None,
            inbox: Some(AsyncFd::new(inbox)?),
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

    /// Unlike the exec prohibition latch, the sequence advances only on an
    /// actual read. A prior latch, reader transfer or IO error is not a signal.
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
                let Some(inbox) = inbox.as_ref() else {
                    return Poll::Pending;
                };
                let mut ready = match inbox.poll_read_ready(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(_)) => {
                        *shutdown = true;
                        *read_failed = true;
                        return Poll::Ready(None);
                    }
                    Poll::Ready(Ok(ready)) => ready,
                };
                // Latch before consuming. Only an empty/spurious readiness clears
                // this provisional latch, under the same transfer-excluding mutex.
                let previously_latched = std::mem::replace(shutdown, true);
                let result = ready.try_io(|inbox| {
                    let signals = match watchdog {
                        Some(observer) => observer
                            .read_pending(inbox.get_ref().as_raw_fd(), || {
                                inbox.get_ref().read_pending()
                            }),
                        None => inbox.get_ref().read_pending(),
                    }?;
                    // A drained signalfd can still have cached reactor readiness
                    // from the previous batch. Rearm it before waiting again.
                    if signals.is_empty() {
                        Err(io::ErrorKind::WouldBlock.into())
                    } else {
                        Ok(signals)
                    }
                });
                drop(ready);
                match result {
                    Err(_) => {
                        *shutdown = previously_latched;
                        // poll_read_ready may have returned cached readiness
                        // without registering this waker.
                    }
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
    pub(super) fn receipts(&self) -> u64 {
        self.0.lock().unwrap().receipts
    }
    pub fn stop(&self) -> io::Result<StoppedSignals> {
        let inbox = self
            .0
            .lock()
            .unwrap()
            .inbox
            .take()
            .ok_or_else(|| io::Error::other("signal reader already transferred"))?;
        Ok(StoppedSignals {
            owner: self.clone(),
            inbox: Some(inbox),
        })
    }
}
impl StoppedSignals {
    /// No allocation, logging or signal consumption inside the final latch.
    pub(crate) fn exec_pending(&self) -> io::Result<bool> {
        let state = self.owner.0.lock().unwrap();
        if state.shutdown {
            return Ok(true);
        }
        self.inbox
            .as_ref()
            .expect("owned stopped reader")
            .get_ref()
            .is_pending()
    }

    /// Nonblocking, also covers a shutdown consumed before the transfer.
    pub fn check_pending(&self) -> io::Result<()> {
        let mut state = self.owner.0.lock().unwrap();
        let already_requested = state.shutdown;
        state.shutdown = true;
        let inbox = self.inbox.as_ref().expect("owned stopped reader").get_ref();
        let pending = match &state.watchdog {
            Some(observer) => observer.read_pending(inbox.as_raw_fd(), || inbox.read_pending()),
            None => inbox.read_pending(),
        };
        match &pending {
            Ok(signals) if signals.is_empty() => state.shutdown = already_requested,
            pending => {
                match pending {
                    Ok(signals) => {
                        state.receipts = state.receipts.saturating_add(signals.len() as u64);
                    }
                    Err(_) => state.read_failed = true,
                }
                if let Some(wake) = state.wake.take() {
                    wake.wake();
                }
            }
        }
        pending?;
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
        state.inbox = self.inbox.take();
        if let Some(wake) = state.wake.take() {
            wake.wake();
        }
    }
}
