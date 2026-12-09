//! The count of resident SDK process trees and the one limit on it (ADR 0048, K18).
//!
//! What is counted is a tree that exists or may exist: from the moment a launch is admitted,
//! through its start, its inference, its waits for a tool result or for input, to the moment the
//! session that owns the tree is dropped after its stop. That is not what
//! `max_concurrent_requests` counts (requests that are inferring), and not the number of runs
//! that hold a slot in the hub's table (a slot is also held by a request whose launch is still
//! being refused).
//!
//! A [`ResidentPermit`] is the count of one tree. The session that owns the tree holds it and
//! returns it when it is dropped, so the count follows every way a session ends (a refused
//! launch, an abandoned request, the end of a run, a stop for a restart) without a path of its
//! own. Only a tree whose stop the process guard could not confirm keeps its count, so that the
//! number never says "room" for processes that may still run.
//!
//! The limit decides only whether a *new* tree may start. It never stops or evicts a tree that
//! exists, and a full table is an explicit refusal, never a wait.
//!
//! The one other process tree a run can make is the short check of a rotated credential over a
//! running session's store. It has a slot of its own: one such check at a time in the whole
//! core, the others wait for it (an event, not a clock). It is not counted in the limit, so a
//! check can neither be refused by a full table nor take the place of the next session.

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::{Semaphore, SemaphorePermit};

/// Trees that are counted now, those whose stop is unconfirmed included.
static RESIDENT: AtomicUsize = AtomicUsize::new(0);
/// Of [`RESIDENT`], the trees whose stop the guard could not confirm. They stay counted until
/// the core restarts.
static UNCONFIRMED: AtomicUsize = AtomicUsize::new(0);
/// The slot of the credential check: at most one such tree runs in the whole core.
static CHECK_SLOT: Semaphore = Semaphore::const_new(1);
/// Check trees that run now, and the most that ever ran at once.
static CHECKS_RUNNING: AtomicUsize = AtomicUsize::new(0);
static CHECKS_PEAK: AtomicUsize = AtomicUsize::new(0);

/// The count of one process tree: a place of the limit for a resident one, the slot of the
/// credential check for the other kind. Held by whoever owns the tree.
#[derive(Debug)]
pub struct ResidentPermit(Place);

#[derive(Debug)]
enum Place {
    Resident,
    Check(
        #[expect(dead_code, reason = "holding the slot is its only use")] SemaphorePermit<'static>,
    ),
}

/// Why a new tree was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResidentFull {
    pub limit: u32,
    pub resident: usize,
    pub unconfirmed: usize,
}

impl ResidentPermit {
    /// Admits a new tree if fewer than `limit` are counted. The check and the count are one step,
    /// so concurrent launches never admit more than `limit` between them.
    ///
    /// # Errors
    /// [`ResidentFull`] when `limit` trees are already counted.
    pub fn admit(limit: u32) -> Result<Self, ResidentFull> {
        let limit_trees = usize::try_from(limit).unwrap_or(usize::MAX);
        RESIDENT
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |resident| {
                (resident < limit_trees).then(|| resident + 1)
            })
            .map(|_| Self(Place::Resident))
            .map_err(|resident| ResidentFull {
                limit,
                resident,
                unconfirmed: UNCONFIRMED.load(Ordering::SeqCst),
            })
    }

    /// Counts a tree without asking whether there is room: one that a launch outside the product
    /// client starts (a measurement, a test).
    pub fn counted() -> Self {
        RESIDENT.fetch_add(1, Ordering::SeqCst);
        Self(Place::Resident)
    }

    /// The slot of the credential check over a running session's store. Waits, without a clock,
    /// until no other check tree of the core runs. Not part of the limit: it is neither
    /// refused by a full table nor counted against the next session.
    pub(super) async fn check() -> Self {
        let slot = CHECK_SLOT
            .acquire()
            .await
            .expect("the slot of the credential check is never closed");
        let running = CHECKS_RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
        CHECKS_PEAK.fetch_max(running, Ordering::SeqCst);
        Self(Place::Check(slot))
    }

    /// The tree's stop could not be confirmed: a resident tree stays counted, as a process that
    /// may run. A check tree frees its slot regardless: it is short-lived and killed with its
    /// session's guard, and a slot that never came back would hold every later check forever.
    pub(super) fn keep_counted(self) {
        if matches!(self.0, Place::Resident) {
            UNCONFIRMED.fetch_add(1, Ordering::SeqCst);
            std::mem::forget(self);
        }
    }
}

impl Drop for ResidentPermit {
    fn drop(&mut self) {
        match self.0 {
            Place::Resident => RESIDENT.fetch_sub(1, Ordering::SeqCst),
            Place::Check(_) => CHECKS_RUNNING.fetch_sub(1, Ordering::SeqCst),
        };
    }
}

/// How many resident trees are counted now (the unconfirmed ones included).
pub fn resident_trees() -> usize {
    RESIDENT.load(Ordering::SeqCst)
}

/// The most credential-check trees that ever ran at once in this process (never above 1).
pub fn credential_check_peak() -> usize {
    CHECKS_PEAK.load(Ordering::SeqCst)
}

impl std::fmt::Display for ResidentFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} of {} resident SDK sessions are in use (a session waiting for input or for a tool result counts, and none is evicted)",
            self.resident, self.limit
        )?;
        if self.unconfirmed > 0 {
            write!(
                f,
                "; {} of them could not be confirmed stopped and stay counted until the core restarts",
                self.unconfirmed
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The counters are process-wide: each test runs in a process of its own (nextest), so that it
    // can assert exact values.

    // Given: a limit of 2, one counted tree and one admitted
    // When: a third is asked for, one is dropped, and one is kept as unconfirmed
    // Then: the third is refused with the numbers, the dropped one frees its place, and the
    //       unconfirmed one does not
    #[test]
    fn the_count_follows_admission_return_and_unconfirmed_trees() {
        let base = resident_trees();
        let limit = u32::try_from(base).unwrap() + 2;
        let first = ResidentPermit::admit(limit).unwrap();
        let second = ResidentPermit::admit(limit).unwrap();
        let refused = ResidentPermit::admit(limit).unwrap_err();
        assert_eq!(refused.resident, base + 2);
        assert_eq!(refused.limit, limit);
        let counted = ResidentPermit::counted();
        assert_eq!(
            resident_trees(),
            base + 3,
            "a launch outside the product client is never refused"
        );
        drop(counted);
        drop(first);
        assert_eq!(resident_trees(), base + 1);
        let third = ResidentPermit::admit(limit).unwrap();
        third.keep_counted();
        drop(second);
        assert_eq!(
            resident_trees(),
            base + 1,
            "an unconfirmed tree keeps its count"
        );
        let refused = ResidentPermit::admit(u32::try_from(base).unwrap() + 1).unwrap_err();
        assert!(refused.unconfirmed >= 1);
        assert!(
            refused
                .to_string()
                .contains("could not be confirmed stopped")
        );
    }

    fn poll_once<F: std::future::Future>(
        future: &mut std::pin::Pin<&mut F>,
    ) -> std::task::Poll<F::Output> {
        future
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    }

    // Given: a limit that is full, and then one place short of full
    // When: the credential check asks for its slot, a second check asks while the first runs, and
    //      the next session asks for the last place while a check runs
    // Then: a check is not refused by the full table, only one runs at a time and the second one
    //      waits until the first returns the slot (no clock), and a running check takes no place:
    //      the next session is admitted
    #[tokio::test]
    async fn the_credential_check_has_a_slot_of_its_own_apart_from_the_limit() {
        let base = resident_trees();
        let full = u32::try_from(base).unwrap() + 2;
        let first = ResidentPermit::admit(full).unwrap();
        let second = ResidentPermit::admit(full).unwrap();
        ResidentPermit::admit(full).unwrap_err();

        let check = ResidentPermit::check().await;
        assert_eq!(
            resident_trees(),
            base + 2,
            "a check is not counted in the limit"
        );
        let mut waiting = std::pin::pin!(ResidentPermit::check());
        assert!(
            poll_once(&mut waiting).is_pending(),
            "a second check waits for the first"
        );
        assert_eq!(credential_check_peak(), 1, "the second check did not start");
        drop(check);
        let std::task::Poll::Ready(next) = poll_once(&mut waiting) else {
            panic!("the waiting check runs once the first returned the slot");
        };

        assert_eq!(credential_check_peak(), 1);
        drop(second);

        let one_short = u32::try_from(resident_trees()).unwrap() + 1;
        let admitted = ResidentPermit::admit(one_short)
            .expect("a running check does not take the place of the next session");
        assert_eq!(resident_trees(), base + 2);
        assert_eq!(credential_check_peak(), 1);
        next.keep_counted();
        let mut again = std::pin::pin!(ResidentPermit::check());
        assert!(
            poll_once(&mut again).is_ready(),
            "an unconfirmed check frees its slot"
        );
        drop((first, admitted));
        assert_eq!(resident_trees(), base);
    }
}
