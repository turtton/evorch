//! Deadline and its kind are published in one CAS, without an intermediate Arming.
//!
//! The word holds `deadline_ns << 1 | kind`, so the diagnostic that belongs to
//! the winning deadline can never disagree with it. A candidate only ever
//! replaces the current deadline when it is strictly earlier: a later event
//! cannot extend an armed deadline (K-4).
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) const DORMANT: u64 = 0;
pub(super) const COMPLETED: u64 = u64::MAX - 1;
pub(super) const EXPIRED: u64 = u64::MAX;
/// Irreversible planned capture plus a real signal, in either order.
pub(super) const PLANNED_BUDGET_NS: u64 = 10_000_000_000;
/// Ordinary shutdown: first real signal or the product's teardown start.
/// It is the existing 75 s clean-stop seal budget (which includes the 45 s
/// natural wait) plus 10 s for the exit work after the seal. The 10 s is an
/// allowance, not a measured guarantee.
pub(super) const NORMAL_BUDGET_NS: u64 = 85_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Normal,
    Planned,
}
impl Kind {
    fn budget(self) -> u64 {
        match self {
            Self::Normal => NORMAL_BUDGET_NS,
            Self::Planned => PLANNED_BUDGET_NS,
        }
    }
}
/// The absolute deadline (watchdog clock ns) of an armed state word.
pub(super) fn deadline_of(state: u64) -> u64 {
    state >> 1
}
/// The kind of an armed state word.
#[cfg(target_os = "linux")]
pub(super) fn kind_of(state: u64) -> Kind {
    if state & 1 == 1 {
        Kind::Planned
    } else {
        Kind::Normal
    }
}
fn pack(deadline: u64, kind: Kind) -> Option<u64> {
    deadline
        .checked_mul(2)
        .and_then(|word| word.checked_add(kind as u64))
        .filter(|word| *word < COMPLETED)
}

pub(super) struct Deadline(AtomicU64);
impl Deadline {
    pub(super) fn new() -> Self {
        Self(AtomicU64::new(DORMANT))
    }
    pub(super) fn get(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
    /// Arms, or shortens, the deadline. Returns whether the word changed.
    /// Terminal states stay terminal; an equal or later candidate is ignored.
    pub(super) fn arm(&self, now: u64, kind: Kind) -> bool {
        // Overflow fails closed: a deadline of 1 ns is already due and never
        // collides with Dormant or a sentinel.
        let candidate = now
            .checked_add(kind.budget())
            .and_then(|deadline| pack(deadline, kind))
            .or_else(|| pack(1, kind))
            .expect("a one-nanosecond deadline always packs");
        let mut current = self.get();
        loop {
            if current >= COMPLETED {
                return false;
            }
            if current != DORMANT && deadline_of(current) <= deadline_of(candidate) {
                return false;
            }
            match self
                .0
                .compare_exchange(current, candidate, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(next) => current = next,
            }
        }
    }
    pub(super) fn expire(&self, expected: u64, now: u64) -> bool {
        expected != DORMANT
            && expected < COMPLETED
            && now >= deadline_of(expected)
            && self
                .0
                .compare_exchange(expected, EXPIRED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
    pub(super) fn complete(&self, now: u64) -> bool {
        let mut current = self.get();
        loop {
            if current == COMPLETED {
                return true;
            }
            if current == EXPIRED || (current != DORMANT && now >= deadline_of(current)) {
                return false;
            }
            match self
                .0
                .compare_exchange(current, COMPLETED, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(next) => current = next,
            }
        }
    }
}
