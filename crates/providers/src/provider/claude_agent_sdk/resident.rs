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
//! exists, and nothing here waits: a full table is an explicit refusal.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Trees that are counted now, those whose stop is unconfirmed included.
static RESIDENT: AtomicUsize = AtomicUsize::new(0);
/// Of [`RESIDENT`], the trees whose stop the guard could not confirm. They stay counted until
/// the core restarts.
static UNCONFIRMED: AtomicUsize = AtomicUsize::new(0);

/// The count of one resident process tree, held by whoever owns the tree.
#[derive(Debug)]
pub struct ResidentPermit(());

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
            .map(|_| Self(()))
            .map_err(|resident| ResidentFull {
                limit,
                resident,
                unconfirmed: UNCONFIRMED.load(Ordering::SeqCst),
            })
    }

    /// Counts a tree without asking whether there is room: one that belongs to a session that is
    /// already counted (a check launch over a running session's store), or that a launch outside
    /// the product client starts (a measurement, a test).
    pub fn counted() -> Self {
        RESIDENT.fetch_add(1, Ordering::SeqCst);
        Self(())
    }

    /// The tree's stop could not be confirmed: it stays counted, as a process that may run.
    pub(super) fn keep_counted(self) {
        UNCONFIRMED.fetch_add(1, Ordering::SeqCst);
        std::mem::forget(self);
    }
}

impl Drop for ResidentPermit {
    fn drop(&mut self) {
        RESIDENT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How many resident trees are counted now (the unconfirmed ones included).
pub fn resident_trees() -> usize {
    RESIDENT.load(Ordering::SeqCst)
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

    // The counter is process-wide: one test owns it, so that it can assert exact values.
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
            "a check launch is never refused"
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
}
