//! Process-local fence for the sole writer of a live database. A reader takes
//! an optimistic stamp before the SQLite read. A mutation invalidates the
//! stamp before it starts writing, and leaves it unavailable until commit or
//! rollback. No operation supplied by the reader ever runs under this lock:
//! runtime locks may be held by a thread waiting for the SQLite writer's ACK.
use std::sync::{Arc, Mutex};

#[derive(Debug, Default)]
pub(crate) struct ThreadLedgerClock(Mutex<Ledger>);

#[derive(Debug, Default)]
struct Ledger {
    generation: u64,
    writing: bool,
    sidebar_pending: bool,
}

impl Ledger {
    fn advance(&mut self) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("thread ledger clock exhausted");
    }

    fn settled(&self) -> bool {
        !self.writing && !self.sidebar_pending
    }
}

#[derive(Clone, Debug)]
pub struct ThreadLedgerObservation {
    clock: Arc<ThreadLedgerClock>,
    generation: u64,
}

impl ThreadLedgerClock {
    pub(crate) fn observe(self: &Arc<Self>) -> Option<ThreadLedgerObservation> {
        let stamp = self.0.lock().ok()?;
        stamp.settled().then(|| ThreadLedgerObservation {
            clock: self.clone(),
            generation: stamp.generation,
        })
    }

    pub(crate) fn write<T>(&self, work: impl FnOnce() -> T) -> T {
        {
            let mut state = self.0.lock().expect("thread ledger clock poisoned");
            assert!(!state.writing, "nested thread ledger write");
            state.advance();
            state.writing = true;
        }
        let _writing = WriteGuard(self);
        work()
    }
}

impl ThreadLedgerObservation {
    /// Compare at the memory-only decision point. The check is linearized
    /// with the writer beginning a write, not with its eventual SQL ACK.
    pub fn is_current(&self) -> bool {
        self.clock
            .0
            .lock()
            .is_ok_and(|stamp| stamp.generation == self.generation && stamp.settled())
    }
}

struct WriteGuard<'a>(&'a ThreadLedgerClock);
impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.0.lock() {
            state.writing = false;
        }
    }
}

impl crate::StorageHandle {
    pub fn observe_thread_ledger(&self) -> Option<ThreadLedgerObservation> {
        self.thread_ledger_clock().observe()
    }

    /// Called by the host under the sidebar file lock, before saving. Keep the
    /// observation unavailable across a failed save or deferred projection.
    pub fn sidebar_ledger_save_started(&self) {
        let mut state = self
            .thread_ledger_clock()
            .0
            .lock()
            .expect("thread ledger clock poisoned");
        state.advance();
        state.sidebar_pending = true;
    }

    /// Called under the same file lock only after a complete projection ACK.
    pub fn sidebar_ledger_projection_acknowledged(&self) {
        let mut state = self
            .thread_ledger_clock()
            .0
            .lock()
            .expect("thread ledger clock poisoned");
        state.sidebar_pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_in_flight_write_invalidates_reads_before_it_can_publish() {
        let clock = Arc::new(ThreadLedgerClock::default());
        let read = clock.observe().unwrap();
        let (started, wait) = std::sync::mpsc::channel();
        let (finish, resume) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                clock.write(move || {
                    started.send(()).unwrap();
                    resume.recv().unwrap();
                })
            });
            wait.recv().unwrap();
            assert!(clock.observe().is_none());
            assert!(!read.is_current());
            finish.send(()).unwrap();
        });
        assert!(!read.is_current());
        assert!(clock.observe().unwrap().is_current());
    }
}
