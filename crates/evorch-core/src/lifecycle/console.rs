//! The Windows console callback counts receipts without consuming them.
//! A stopped reader and the final handoff check observe the same counter.
use core_instance::handoff::{BlockedShutdownSignals, ShutdownInbox};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone)]
pub struct OperatorSignals {
    inbox: ShutdownInbox,
    stopped: Arc<AtomicBool>,
}
impl OperatorSignals {
    pub fn new(mask: &BlockedShutdownSignals) -> io::Result<Self> {
        Self::from_inbox(mask.inbox()?)
    }
    pub fn from_inbox(inbox: ShutdownInbox) -> io::Result<Self> {
        Ok(Self {
            inbox,
            stopped: Arc::default(),
        })
    }
    pub(crate) fn set_shutdown_watchdog(
        &self,
        observer: super::shutdown_watchdog::Observer,
    ) -> io::Result<()> {
        observer.installed_hook();
        Ok(())
    }
    pub(super) fn receipts(&self) -> u64 {
        self.inbox.console().receipts()
    }
    pub async fn received(&mut self) {
        self.next_receipt(0).await;
    }
    pub(super) async fn next_receipt(&mut self, after: u64) -> Option<u64> {
        let count = self.inbox.next_receipt(after).await;
        (!self.stopped.load(Ordering::Acquire)).then_some(count)
    }
    pub fn stop(&self) -> io::Result<StoppedSignals> {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return Err(io::Error::other("signal reader already transferred"));
        }
        Ok(StoppedSignals(self.clone()))
    }
}
pub struct StoppedSignals(OperatorSignals);
impl StoppedSignals {
    pub(crate) fn exec_pending(&self) -> io::Result<bool> {
        Ok(self.0.inbox.pending().is_some())
    }
    pub fn check_pending(&self) -> io::Result<()> {
        if self.exec_pending()? {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "shutdown before handoff",
            ))
        } else {
            Ok(())
        }
    }
}
impl Drop for StoppedSignals {
    fn drop(&mut self) {
        self.0.stopped.store(false, Ordering::Release);
    }
}
