//! A process table that stops a retiring session at its first look, so that a test can act while
//! the end of a run is pending, without waiting on a clock.
use std::sync::{Arc, Mutex};

use providers::provider::claude_agent_sdk::{LinuxProc, ProcSource, ProcStat};

/// The process table of the run's retiring session, held at its first look until released.
pub struct Held {
    pub reached: Arc<tokio::sync::Notify>,
    pub release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Held {
    /// The table to install, what `notified()` waits on until it is first looked at, and the
    /// sender whose drop lets every look through.
    pub fn new() -> (
        Arc<Self>,
        Arc<tokio::sync::Notify>,
        std::sync::mpsc::Sender<()>,
    ) {
        let reached = Arc::new(tokio::sync::Notify::new());
        let (release, released) = std::sync::mpsc::channel();
        let held = Arc::new(Self {
            reached: Arc::clone(&reached),
            release: Mutex::new(released),
        });
        (held, reached, release)
    }

    fn hold(&self) {
        self.reached.notify_one();
        let _ = self.release.lock().unwrap().recv();
    }
}

impl ProcSource for Held {
    fn pids(&self) -> Result<Vec<u32>, String> {
        self.hold();
        LinuxProc.pids()
    }
    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        self.hold();
        LinuxProc.stat(pid)
    }
    fn stat_recorded(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        self.hold();
        LinuxProc.stat_recorded(pid)
    }
    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        self.hold();
        LinuxProc.ns_pids(pid)
    }
}
