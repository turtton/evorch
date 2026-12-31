//! Who may have a picture taken of another conversation's page: the threads of the lanes the
//! selected lead has expanded on its board (F2b).
//!
//! A grant is a number that is never reissued. A capture carries it from start to display and is
//! dropped as soon as the ledger no longer holds it, so a lane that left, was collapsed or moved,
//! or another selection, ends what was started for it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use workbench_protocol::{
    ids::{ProjectId, ThreadId},
    namespaces::artifacts::ArtifactRef,
};

use crate::core_client::card_snapshots::Holder;

/// The lead whose board is served, with the project its conversation is in.
pub(in crate::core_client) type Serving = Option<(ProjectId, ThreadId)>;

/// Clone it to read the grants without holding the shared lock.
#[derive(Debug, Default, Clone)]
pub(in crate::core_client) struct LaneGrants {
    serving: Serving,
    /// The number of each granted lane thread of `serving`.
    grants: BTreeMap<ThreadId, u64>,
    /// The number given last: it survives every change, so none is given twice.
    next: u64,
}

impl LaneGrants {
    /// The selection shows `serving`: another one than before ends every grant at once.
    pub(in crate::core_client) fn follow(&mut self, serving: Serving) {
        if self.serving != serving {
            self.serving = serving;
            self.grants.clear();
        }
    }

    /// The board of `from` has these lane threads expanded. It is heard only while `from` is
    /// still served, so a late answer about an earlier selection grants nothing.
    pub(in crate::core_client) fn publish(&mut self, from: &Serving, threads: BTreeSet<ThreadId>) {
        if from.is_none() || *from != self.serving {
            return;
        }
        self.grants.retain(|thread, _| threads.contains(thread));
        for thread in threads {
            self.grants.entry(thread).or_insert_with(|| {
                self.next += 1;
                self.next
            });
        }
    }

    /// The number under which the pages of `lane_thread` may be read for `lead`'s board.
    pub(in crate::core_client) fn grant(
        &self,
        project: &ProjectId,
        lead: &ThreadId,
        lane_thread: &ThreadId,
    ) -> Option<u64> {
        let (served_project, served) = self.serving.as_ref()?;
        if served_project != project || served != lead {
            return None;
        }
        self.grants.get(lane_thread).copied()
    }
}

/// One ledger shared by the window, the Lanes feature that fills it and the Browser feature that
/// reads it. Its lock is a leaf: it is never held while anything else is called.
#[derive(Debug, Default, Clone)]
pub(in crate::core_client) struct SharedGrants(Arc<Mutex<LaneGrants>>);

impl SharedGrants {
    pub(in crate::core_client) fn lock(&self) -> MutexGuard<'_, LaneGrants> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A page of a lane's thread that the board drew in view, under that lane's grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanePage {
    pub lead: ThreadId,
    pub grant: u64,
    pub artifact: ArtifactRef,
}

impl LanePage {
    /// Whose picture of the page is made and shown.
    pub fn holder(&self) -> Holder {
        Holder::LaneBoard {
            lead: self.lead.clone(),
            grant: self.grant,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> ProjectId {
        ProjectId::new("p").unwrap()
    }

    fn thread(id: &str) -> ThreadId {
        ThreadId::new(id).unwrap()
    }

    fn serving(lead: &str) -> Serving {
        Some((project(), thread(lead)))
    }

    fn lanes(ids: &[&str]) -> BTreeSet<ThreadId> {
        ids.iter().map(|id| thread(id)).collect()
    }

    fn of(ledger: &LaneGrants, lead: &str, lane: &str) -> Option<u64> {
        ledger.grant(&project(), &thread(lead), &thread(lane))
    }

    #[test]
    fn a_lane_keeps_its_number_until_it_leaves_and_never_gets_it_again() {
        let mut ledger = LaneGrants::default();
        ledger.follow(serving("a"));
        ledger.publish(&serving("a"), lanes(&["x", "y"]));
        let (x, y) = (
            of(&ledger, "a", "x").unwrap(),
            of(&ledger, "a", "y").unwrap(),
        );
        assert_ne!(x, y);

        ledger.follow(serving("a"));
        ledger.publish(&serving("a"), lanes(&["x"]));
        assert_eq!(of(&ledger, "a", "x"), Some(x));
        assert_eq!(of(&ledger, "a", "y"), None);

        ledger.publish(&serving("a"), lanes(&["x", "y"]));
        assert!(of(&ledger, "a", "y").unwrap() > x.max(y));
    }

    #[test]
    fn only_the_served_board_is_heard_and_a_return_is_a_new_grant() {
        let mut ledger = LaneGrants::default();
        ledger.publish(&None, lanes(&["x"]));
        assert_eq!(of(&ledger, "a", "x"), None);
        ledger.follow(serving("a"));
        ledger.publish(&serving("a"), lanes(&["x"]));
        let first = of(&ledger, "a", "x").unwrap();

        ledger.follow(serving("b"));
        assert_eq!(of(&ledger, "a", "x"), None);
        // A late answer about the board left grants nothing.
        ledger.publish(&serving("a"), lanes(&["x"]));
        assert_eq!(of(&ledger, "a", "x"), None);
        assert_eq!(of(&ledger, "b", "x"), None);

        ledger.follow(serving("a"));
        assert_eq!(of(&ledger, "a", "x"), None);
        ledger.publish(&serving("a"), lanes(&["x"]));
        assert!(of(&ledger, "a", "x").unwrap() > first);

        let other = ProjectId::new("q").unwrap();
        assert_eq!(ledger.grant(&other, &thread("a"), &thread("x")), None);
    }
}
