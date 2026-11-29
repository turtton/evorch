//! Process-local fence for the sole writer of a live database. A reader takes
//! an optimistic stamp before the SQLite read. A mutation invalidates the
//! stamp before it starts writing, and leaves it unavailable until commit or
//! rollback. No operation supplied by the reader ever runs under this lock:
//! runtime locks may be held by a thread waiting for the SQLite writer's ACK.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Default)]
pub(crate) struct ThreadLedgerClock {
    ledger: Mutex<Ledger>,
    // Separate from retained/restart authority: lane input and reports are not
    // changes to ownership. Odd means in flight (or permanently exhausted).
    close: AtomicU64,
}

#[derive(Debug, Default)]
struct Ledger {
    generation: u64,
    writing: bool,
}

impl Ledger {
    fn advance(&mut self) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("thread ledger clock exhausted");
    }

    fn settled(&self) -> bool {
        !self.writing
    }
}

#[derive(Clone, Debug)]
pub struct ThreadLedgerObservation {
    clock: Arc<ThreadLedgerClock>,
    generation: u64,
}

#[derive(Debug)]
pub struct CloseCleanupObservation {
    clock: Arc<ThreadLedgerClock>,
    generation: u64,
}

impl ThreadLedgerClock {
    pub(crate) fn observe(self: &Arc<Self>) -> Option<ThreadLedgerObservation> {
        let stamp = self.ledger.lock().ok()?;
        stamp.settled().then(|| ThreadLedgerObservation {
            clock: self.clone(),
            generation: stamp.generation,
        })
    }

    pub(crate) fn write<T>(&self, work: impl FnOnce() -> T) -> T {
        {
            let mut state = self.ledger.lock().expect("thread ledger clock poisoned");
            assert!(!state.writing, "nested thread ledger write");
            state.advance();
            state.writing = true;
        }
        let _writing = WriteGuard(self);
        self.write_close(work)
    }

    fn observe_close(self: &Arc<Self>) -> Option<CloseCleanupObservation> {
        let generation = self.close.load(Ordering::SeqCst);
        generation
            .is_multiple_of(2)
            .then(|| CloseCleanupObservation {
                clock: self.clone(),
                generation,
            })
    }

    /// Only the single writer can enter here. Revoke old observations before
    /// SQL starts, and refuse new ones until the transaction has committed or
    /// rolled back. At saturation (odd) all future cleanup is refused.
    pub(crate) fn write_close<T>(&self, work: impl FnOnce() -> T) -> T {
        let prior = self.close.load(Ordering::SeqCst);
        if prior == u64::MAX {
            return work();
        }
        assert!(prior.is_multiple_of(2), "nested close cleanup write");
        self.close.store(prior + 1, Ordering::SeqCst);
        let _writing = CloseWriteGuard(&self.close, prior.saturating_add(2));
        work()
    }

    pub(crate) fn write_close_if<T>(&self, may_change_close: bool, work: impl FnOnce() -> T) -> T {
        if may_change_close {
            self.write_close(work)
        } else {
            work()
        }
    }
}

impl CloseCleanupObservation {
    /// The cleanup linearization point: one atomic load under the runtime's
    /// usage gate, immediately before publishing the file operation.
    pub fn is_current(&self) -> bool {
        self.clock.close.load(Ordering::SeqCst) == self.generation
    }
}

impl ThreadLedgerObservation {
    /// Compare at the memory-only decision point. The check is linearized
    /// with the writer beginning a write, not with its eventual SQL ACK.
    pub fn is_current(&self) -> bool {
        self.clock
            .ledger
            .lock()
            .is_ok_and(|stamp| stamp.generation == self.generation && stamp.settled())
    }
}

struct WriteGuard<'a>(&'a ThreadLedgerClock);
impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.ledger.lock() {
            state.writing = false;
        }
    }
}

struct CloseWriteGuard<'a>(&'a AtomicU64, u64);
impl Drop for CloseWriteGuard<'_> {
    fn drop(&mut self) {
        self.0.store(self.1, Ordering::SeqCst);
    }
}

impl crate::StorageHandle {
    pub fn observe_thread_ledger(&self) -> Option<ThreadLedgerObservation> {
        self.thread_ledger_clock().observe()
    }

    /// Capture before reading the close reason from the same live database.
    /// The caller must hold the core's exclusive DB/root writer authority.
    pub fn observe_close_cleanup(&self) -> Option<CloseCleanupObservation> {
        self.thread_ledger_clock().observe_close()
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

    #[test]
    fn close_observations_fail_during_sql_and_stay_revoked_after_rollback() {
        let clock = Arc::new(ThreadLedgerClock::default());
        let before = clock.observe_close().unwrap();
        let retained = clock.observe().unwrap();
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE example (id INTEGER)")
            .unwrap();
        clock.write_close(|| {
            let tx = db.transaction().unwrap();
            tx.execute("INSERT INTO example VALUES (1)", []).unwrap();
            assert!(!before.is_current());
            assert!(clock.observe_close().is_none());
            tx.rollback().unwrap();
            assert!(clock.observe_close().is_none());
        });
        assert!(!before.is_current());
        assert!(clock.observe_close().unwrap().is_current());
        assert!(retained.is_current());
        let remaining: u64 = db
            .query_row("SELECT count(*) FROM example", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn saturated_close_generation_cannot_reissue_an_old_observation() {
        let clock = Arc::new(ThreadLedgerClock::default());
        clock.close.store(u64::MAX - 1, Ordering::SeqCst);
        let observed = clock.observe_close().unwrap();
        clock.write_close(|| assert!(clock.observe_close().is_none()));
        assert!(!observed.is_current());
        clock.write_close(|| assert!(!observed.is_current()));
        assert!(clock.observe_close().is_none());
    }
}
