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
//! The limit is the core's, one value kept here beside the count, not a copy a client or a step
//! carries: a run that is restored or continued after a reload asks for its place under the
//! limit that is in force when it asks. Only the place that applies the core's configuration
//! sets it ([`set_max_resident_sessions`]: at startup, and at a reload that succeeded). Lowering
//! it cancels nothing that exists; it only refuses the places that would be new.
//!
//! The one other process tree a run can make is the short check of a rotated credential over a
//! running session's store. It has a slot of its own: one such check at a time in the whole
//! core, the others wait for it (an event, not a clock). It is not counted in the limit, so a
//! check can neither be refused by a full table nor take the place of the next session.

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::{Semaphore, SemaphorePermit};

/// Trees that are counted now, those whose stop is unconfirmed included.
static RESIDENT: AtomicUsize = AtomicUsize::new(0);
/// The limit on [`RESIDENT`] that a new tree is admitted under.
static LIMIT: AtomicUsize = AtomicUsize::new(config::DEFAULT_MAX_RESIDENT_SESSIONS as usize);
/// Of [`RESIDENT`], the trees whose stop the guard could not confirm. They stay counted until
/// the core restarts.
static UNCONFIRMED: AtomicUsize = AtomicUsize::new(0);
/// The slot of the credential check: at most one such tree runs in the whole core.
static CHECK_SLOT: Semaphore = Semaphore::const_new(1);
/// How many auxiliary trees (title, routing, escalation review) may run at once, apart from the
/// resident limit and from the credential check.
pub const AUXILIARY_SLOTS: usize = 2;
/// The auxiliary slots. Waiting is first come, first served, and a slot whose tree could not be
/// confirmed stopped is never returned: it stays occupied until the core restarts.
static AUX_SLOT: Semaphore = Semaphore::const_new(AUXILIARY_SLOTS);
/// The slot of the sign-in (`sign_in.rs`): at most one sign-in in the whole core, over its login
/// tree and then its probe tree, one after the other. It is never waited for, and a slot whose
/// tree could not be confirmed stopped is never returned: it stays occupied until the core
/// restarts.
static SIGN_IN_SLOT: Semaphore = Semaphore::const_new(1);
static SIGN_IN_RUNNING: AtomicUsize = AtomicUsize::new(0);
static SIGN_IN_PEAK: AtomicUsize = AtomicUsize::new(0);
static SIGN_IN_UNCONFIRMED: AtomicUsize = AtomicUsize::new(0);
/// Auxiliary trees that are counted now (the unconfirmed ones included), and the most at once.
static AUX_RUNNING: AtomicUsize = AtomicUsize::new(0);
static AUX_PEAK: AtomicUsize = AtomicUsize::new(0);
/// Of [`AUX_RUNNING`], the trees whose stop could not be confirmed.
static AUX_UNCONFIRMED: AtomicUsize = AtomicUsize::new(0);
/// How many requests wait for an auxiliary slot now.
static AUX_WAITING: std::sync::LazyLock<tokio::sync::watch::Sender<usize>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// A request waiting for an auxiliary slot; it stops waiting when it is dropped.
struct Waiting;

impl Waiting {
    fn begin() -> Self {
        AUX_WAITING.send_modify(|waiting| *waiting += 1);
        Self
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        AUX_WAITING.send_modify(|waiting| *waiting -= 1);
    }
}

/// How many requests wait for an auxiliary slot, as an event a caller can await.
pub fn auxiliary_waiting() -> tokio::sync::watch::Receiver<usize> {
    AUX_WAITING.subscribe()
}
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
    Auxiliary(
        #[expect(dead_code, reason = "holding the slot is its only use")] SemaphorePermit<'static>,
    ),
    SignIn(
        #[expect(dead_code, reason = "holding the slot is its only use")] SemaphorePermit<'static>,
    ),
}

/// Why the sign-in slot was not given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInSlotRefused {
    /// A sign-in is in progress.
    Busy,
    /// A tree of an earlier sign-in could not be confirmed stopped: no sign-in starts until the
    /// core restarts.
    NeedsRestart,
}

/// Why a new tree was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResidentFull {
    pub limit: u32,
    pub resident: usize,
    pub unconfirmed: usize,
}

impl ResidentPermit {
    /// Admits a new tree if fewer than the limit in force are counted. The limit is read and the
    /// count made in one atomic step, with nothing held across it, so concurrent launches never
    /// admit more than the limit between them.
    ///
    /// # Errors
    /// [`ResidentFull`] when the limit's number of trees are already counted.
    pub fn admit() -> Result<Self, ResidentFull> {
        let seen = std::cell::Cell::new(0);
        RESIDENT
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |resident| {
                let limit = LIMIT.load(Ordering::SeqCst);
                seen.set(limit);
                (resident < limit).then(|| resident + 1)
            })
            .map(|_| Self(Place::Resident))
            .map_err(|resident| ResidentFull {
                limit: u32::try_from(seen.get()).unwrap_or(u32::MAX),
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
    /// An auxiliary tree keeps its slot like a resident one keeps its place: two such trees that
    /// may still run are all that the slots allow.
    pub(super) fn keep_counted(self) {
        match self.0 {
            Place::Resident => {
                UNCONFIRMED.fetch_add(1, Ordering::SeqCst);
                std::mem::forget(self);
            }
            Place::Auxiliary(_) => {
                AUX_UNCONFIRMED.fetch_add(1, Ordering::SeqCst);
                std::mem::forget(self);
            }
            Place::SignIn(_) => {
                SIGN_IN_UNCONFIRMED.fetch_add(1, Ordering::SeqCst);
                std::mem::forget(self);
            }
            Place::Check(_) => {}
        }
    }

    /// The slot of the one sign-in of the core.
    ///
    /// # Errors
    /// [`SignInSlotRefused`]: another sign-in holds it, or one of its trees could not be
    /// confirmed stopped and the core has to restart first.
    pub(super) fn sign_in() -> Result<Self, SignInSlotRefused> {
        if SIGN_IN_UNCONFIRMED.load(Ordering::SeqCst) > 0 {
            return Err(SignInSlotRefused::NeedsRestart);
        }
        let slot = SIGN_IN_SLOT
            .try_acquire()
            .map_err(|_| SignInSlotRefused::Busy)?;
        let running = SIGN_IN_RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
        SIGN_IN_PEAK.fetch_max(running, Ordering::SeqCst);
        Ok(Self(Place::SignIn(slot)))
    }

    /// A slot for one auxiliary tree. Waits, first come first served, until one of the
    /// [`AUXILIARY_SLOTS`] is free; the caller bounds the wait (a deadline and a cancel) by
    /// dropping this future, which takes nothing.
    pub(super) async fn auxiliary() -> Self {
        let waiting = Waiting::begin();
        let slot = AUX_SLOT
            .acquire()
            .await
            .expect("the auxiliary slots are never closed");
        drop(waiting);
        let running = AUX_RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
        AUX_PEAK.fetch_max(running, Ordering::SeqCst);
        Self(Place::Auxiliary(slot))
    }
}

impl Drop for ResidentPermit {
    fn drop(&mut self) {
        match self.0 {
            Place::Resident => RESIDENT.fetch_sub(1, Ordering::SeqCst),
            Place::Check(_) => CHECKS_RUNNING.fetch_sub(1, Ordering::SeqCst),
            Place::Auxiliary(_) => AUX_RUNNING.fetch_sub(1, Ordering::SeqCst),
            Place::SignIn(_) => SIGN_IN_RUNNING.fetch_sub(1, Ordering::SeqCst),
        };
    }
}

/// Sets the limit that new trees are admitted under, for the whole core. Only the place that
/// applies the core's configuration calls this (startup, and a reload that succeeded).
pub fn set_max_resident_sessions(limit: u32) {
    LIMIT.store(
        usize::try_from(limit).unwrap_or(usize::MAX),
        Ordering::SeqCst,
    );
}

/// The limit in force.
pub fn max_resident_sessions() -> u32 {
    u32::try_from(LIMIT.load(Ordering::SeqCst)).unwrap_or(u32::MAX)
}

/// How many resident trees are counted now (the unconfirmed ones included).
pub fn resident_trees() -> usize {
    RESIDENT.load(Ordering::SeqCst)
}

/// The sign-in trees that run now, the most that ever ran at once (never above 1), and how many
/// could not be confirmed stopped and keep the slot until the core restarts.
pub fn sign_in_trees() -> (usize, usize, usize) {
    (
        SIGN_IN_RUNNING.load(Ordering::SeqCst),
        SIGN_IN_PEAK.load(Ordering::SeqCst),
        SIGN_IN_UNCONFIRMED.load(Ordering::SeqCst),
    )
}

/// The most credential-check trees that ever ran at once in this process (never above 1).
pub fn credential_check_peak() -> usize {
    CHECKS_PEAK.load(Ordering::SeqCst)
}

/// How many auxiliary trees are counted now (the unconfirmed ones included), the most that ever
/// were at once (never above [`AUXILIARY_SLOTS`]), and how many of them could not be confirmed
/// stopped and keep their slot until the core restarts.
pub fn auxiliary_trees() -> (usize, usize, usize) {
    (
        AUX_RUNNING.load(Ordering::SeqCst),
        AUX_PEAK.load(Ordering::SeqCst),
        AUX_UNCONFIRMED.load(Ordering::SeqCst),
    )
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

    fn admit_under(limit: u32) -> Result<ResidentPermit, ResidentFull> {
        set_max_resident_sessions(limit);
        ResidentPermit::admit()
    }

    // Given: two trees admitted under a limit of 2
    // When: the limit is lowered to 1, a third tree asks, and the limit is raised again
    // Then: the two trees are not cancelled and keep their count, the new one is refused under
    //       the limit in force when it asks (not the one in force when the others were
    //       admitted), and it is admitted once the limit allows
    #[test]
    fn a_lowered_limit_refuses_only_a_new_tree_and_cancels_none() {
        let base = resident_trees();
        let two = u32::try_from(base).unwrap() + 2;
        let first = admit_under(two).unwrap();
        let second = ResidentPermit::admit().unwrap();
        set_max_resident_sessions(two - 1);
        assert_eq!(max_resident_sessions(), two - 1);
        let refused = ResidentPermit::admit().unwrap_err();
        assert_eq!((refused.limit, refused.resident), (two - 1, base + 2));
        assert_eq!(resident_trees(), base + 2, "no tree is cancelled");
        set_max_resident_sessions(two + 1);
        let third = ResidentPermit::admit().unwrap();
        drop((first, second, third));
        assert_eq!(resident_trees(), base);
    }

    // Given: a limit of 2, one counted tree and one admitted
    // When: a third is asked for, one is dropped, and one is kept as unconfirmed
    // Then: the third is refused with the numbers, the dropped one frees its place, and the
    //       unconfirmed one does not
    #[test]
    fn the_count_follows_admission_return_and_unconfirmed_trees() {
        let base = resident_trees();
        let limit = u32::try_from(base).unwrap() + 2;
        let first = admit_under(limit).unwrap();
        let second = admit_under(limit).unwrap();
        let refused = admit_under(limit).unwrap_err();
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
        let third = admit_under(limit).unwrap();
        third.keep_counted();
        drop(second);
        assert_eq!(
            resident_trees(),
            base + 1,
            "an unconfirmed tree keeps its count"
        );
        let refused = admit_under(u32::try_from(base).unwrap() + 1).unwrap_err();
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
        let first = admit_under(full).unwrap();
        let second = admit_under(full).unwrap();
        admit_under(full).unwrap_err();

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
        let admitted = admit_under(one_short)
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
