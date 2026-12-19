//! A bounded wait for the shared sidebar lock, for the user's send only.
//!
//! A background holder (retention cleanup, an online snapshot, a close projection) keeps
//! `sidebar.json.lock` for a short while. [`SidebarStore::lock`] never waits, so a send that met a
//! holder used to be turned away at once. A send now retries `try_lock` within one budget that all
//! of its lock sites share; when it is spent the send gets the same `Busy` as before. Only
//! `StoreError::Busy` is retried: a real I/O or parse error is returned at once.
use std::cell::Cell;
use std::time::{Duration, Instant};
use workspace_state::{SidebarLock, SidebarStore, StoreError};

/// How long one send waits for the sidebar lock, counted from its first `Busy`.
pub const SEND_LOCK_BUDGET: Duration = Duration::from_millis(200);
/// The longest single pause between two attempts.
pub const SEND_LOCK_STEP: Duration = Duration::from_millis(10);

/// The places of a send that take the sidebar lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendLockSite {
    Register,
    ModelChoice,
    AttachmentArchive,
    AttachmentWorkspace,
}

/// What a send does after it met a holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterBusy {
    Retry,
    Spent,
}

/// How a send waits. The production implementation sleeps; a test replaces it to see each attempt
/// and to decide when the budget is spent, so no test depends on the clock.
pub trait SendLockWait: Send + Sync {
    /// Called before the first attempt of a site; production does nothing.
    fn before_attempt(&self, _site: SendLockSite) {}
    /// Called after a real `StoreError::Busy`. `deadline` is the send's shared deadline, `None`
    /// until the first `Busy`.
    fn after_busy(&self, site: SendLockSite, deadline: &mut Option<Instant>) -> AfterBusy;
}

/// The production wait: pause, never past the shared deadline.
pub(crate) struct Sleep;
impl SendLockWait for Sleep {
    fn after_busy(&self, _site: SendLockSite, deadline: &mut Option<Instant>) -> AfterBusy {
        match next_pause(Instant::now(), deadline) {
            Some(pause) => {
                std::thread::sleep(pause);
                AfterBusy::Retry
            }
            None => AfterBusy::Spent,
        }
    }
}

/// The deadline is fixed by the first `Busy` and never moves. Returns the next pause, or `None`
/// once the deadline has come.
pub(crate) fn next_pause(now: Instant, deadline: &mut Option<Instant>) -> Option<Duration> {
    let end = *deadline.get_or_insert(now + SEND_LOCK_BUDGET);
    let left = end.saturating_duration_since(now);
    (!left.is_zero()).then(|| left.min(SEND_LOCK_STEP))
}

/// One send's wait, shared by all of its lock sites. Lives on the stack of the send.
pub(crate) struct SendLockBudget<'a> {
    wait: &'a dyn SendLockWait,
    deadline: Cell<Option<Instant>>,
}
impl<'a> SendLockBudget<'a> {
    pub(crate) fn new(wait: &'a dyn SendLockWait) -> Self {
        Self {
            wait,
            deadline: Cell::new(None),
        }
    }
}

/// `store.lock()`, retried within the send's budget. Without a budget (everything but the user's
/// send) it is a single attempt, as before.
pub(crate) fn acquire(
    store: &SidebarStore,
    budget: Option<&SendLockBudget<'_>>,
    site: SendLockSite,
) -> Result<SidebarLock, StoreError> {
    let Some(budget) = budget else {
        return store.lock();
    };
    budget.wait.before_attempt(site);
    loop {
        match store.lock() {
            Err(StoreError::Busy) => {}
            other => return other,
        }
        let mut deadline = budget.deadline.get();
        let next = budget.wait.after_busy(site, &mut deadline);
        budget.deadline.set(deadline);
        if next == AfterBusy::Spent {
            return Err(StoreError::Busy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Records every call and spends the budget after `retries` `Busy`s.
    struct Script {
        retries: usize,
        calls: Mutex<Vec<String>>,
    }
    impl Script {
        fn new(retries: usize) -> Self {
            Self {
                retries,
                calls: Mutex::default(),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }
    impl SendLockWait for Script {
        fn before_attempt(&self, site: SendLockSite) {
            self.calls.lock().unwrap().push(format!("before {site:?}"));
        }
        fn after_busy(&self, site: SendLockSite, _: &mut Option<Instant>) -> AfterBusy {
            let mut calls = self.calls.lock().unwrap();
            calls.push(format!("busy {site:?}"));
            let busy = calls.iter().filter(|c| c.starts_with("busy")).count();
            if busy > self.retries {
                AfterBusy::Spent
            } else {
                AfterBusy::Retry
            }
        }
    }

    fn store() -> (tempfile::TempDir, SidebarStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SidebarStore::new(dir.path().join("sidebar.json"));
        (dir, store)
    }

    // Given: no pause has been asked for / When: pauses are asked at synthetic instants
    // Then: the first call fixes the deadline, a pause is the smaller of the step and what is
    // left, and nothing is left at the deadline
    #[test]
    fn the_deadline_is_fixed_by_the_first_busy_and_never_moves() {
        // The contract values are written out here, not read from the constants.
        let budget = Duration::from_millis(200);
        let t0 = Instant::now();
        let mut deadline = None;
        assert_eq!(
            next_pause(t0, &mut deadline),
            Some(Duration::from_millis(10))
        );
        assert_eq!(deadline, Some(t0 + budget));
        let near = t0 + budget - Duration::from_millis(5);
        assert_eq!(
            next_pause(near, &mut deadline),
            Some(Duration::from_millis(5))
        );
        assert_eq!(next_pause(t0 + budget, &mut deadline), None);
        assert_eq!(
            next_pause(t0 + budget * 3, &mut deadline),
            None,
            "a later call does not make a new deadline"
        );
        assert_eq!(deadline, Some(t0 + budget));
    }

    // Given: another file descriptor holds the lock / When: a call without a budget asks for it
    // Then: it is a single attempt: Busy, and the wait is never consulted
    #[test]
    fn without_a_budget_a_held_lock_is_busy_at_once() {
        let (_dir, store) = store();
        let held = store.lock().unwrap();
        assert!(matches!(
            acquire(&store, None, SendLockSite::Register),
            Err(StoreError::Busy)
        ));
        drop(held);
    }

    // Given: nobody holds the lock / When: a send asks for it
    // Then: the first attempt wins: one `before_attempt`, no pause
    #[test]
    fn an_uncontended_acquire_never_pauses() {
        let (_dir, store) = store();
        let wait = Script::new(0);
        let budget = SendLockBudget::new(&wait);
        let lock = acquire(&store, Some(&budget), SendLockSite::ModelChoice).unwrap();
        assert_eq!(wait.calls(), ["before ModelChoice"]);
        drop(lock);
    }

    // Given: the lock is held and the wait spends the budget at the second Busy
    // When: a send asks for it / Then: one retry happened, then Busy
    #[test]
    fn a_spent_budget_ends_in_busy() {
        let (_dir, store) = store();
        let held = store.lock().unwrap();
        let wait = Script::new(1);
        let budget = SendLockBudget::new(&wait);
        let result = acquire(&store, Some(&budget), SendLockSite::Register);
        assert!(matches!(result, Err(StoreError::Busy)));
        assert_eq!(
            wait.calls(),
            ["before Register", "busy Register", "busy Register"]
        );
        drop(held);
    }

    // Given: the lock file cannot be opened / When: a send asks for it
    // Then: the I/O error comes back at once and the wait is never asked to retry
    #[test]
    fn a_real_lock_error_is_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let store = SidebarStore::new(dir.path().join("missing").join("sidebar.json"));
        let wait = Script::new(5);
        let budget = SendLockBudget::new(&wait);
        let result = acquire(&store, Some(&budget), SendLockSite::Register);
        assert!(matches!(result, Err(StoreError::Io(_))), "{result:?}");
        assert_eq!(wait.calls(), ["before Register"]);
    }
}
