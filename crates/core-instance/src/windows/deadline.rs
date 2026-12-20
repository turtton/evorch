//! Cover the physical ownership checks and their potentially blocking I/O.
//! The ordinary boot watchdog starts before this monitor is disarmed.
use super::{BootDeadline, BootFailure, BootWatchdog, invalid, monotonic_ns};
use crate::Instance;
use std::{
    io,
    sync::{
        Arc,
        mpsc::{self, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub struct PhysicalAdoptDeadline {
    deadline: BootDeadline,
    cancel: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}
impl PhysicalAdoptDeadline {
    pub fn start(deadline: BootDeadline) -> io::Result<Self> {
        deadline.validate()?;
        if monotonic_ns()? >= deadline.deadline_ns() {
            return Err(invalid());
        }
        let (cancel, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("handoff-adopt-deadline".into())
            .spawn(move || {
                while let Some(ns) = monotonic_ns()
                    .ok()
                    .and_then(|now| deadline.deadline_ns().checked_sub(now))
                    .filter(|ns| *ns != 0)
                {
                    if receiver.recv_timeout(Duration::from_nanos(ns).min(Duration::from_secs(1)))
                        != Err(RecvTimeoutError::Timeout)
                    {
                        return;
                    }
                }
                // The incoming process has not established ownership.
                // Do not run destructors that may themselves be blocked on I/O.
                super::exit_immediately(BootFailure::BeforeAdopt.exit_code())
            })?;
        Ok(Self {
            deadline,
            cancel,
            thread: Some(thread),
        })
    }
    pub fn into_watchdog(self, instance: Arc<Instance>) -> io::Result<BootWatchdog> {
        BootWatchdog::start(instance, self.deadline)
    }
}
impl Drop for PhysicalAdoptDeadline {
    fn drop(&mut self) {
        let _ = self.cancel.send(());
        if let Some(monitor) = self.thread.take() {
            let _ = monitor.join();
        }
    }
}
