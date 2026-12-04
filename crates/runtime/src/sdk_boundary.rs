//! The run's pending continuation boundary for the Claude Agent SDK backend: the facts the
//! runtime has established since the last request, declared as one
//! [`providers::sdk_boundary::SdkBoundary`] for the next attempt.
//!
//! This only carries facts to the request they describe. No continuation path hangs on it:
//! the SDK client still refuses everything it refused before.

use providers::{
    cache_observation::CacheMarks,
    sdk_boundary::{BoundaryFact, RestartFact, SdkBoundary},
};

/// What a planned or cold restart consumed, recorded when the tool evidence was consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConsumedToolEvidence {
    /// `true` when the evidence came from a cold start, not from a planned handoff.
    pub cold: bool,
    pub fact: RestartFact,
}

/// How this process came to own a restored run, when it was a restart at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartOrigin {
    Planned,
    Cold,
}

/// The restart fact of a run restored by a restart: planned when a handoff's tool evidence was
/// consumed for it or this process adopted a planned handoff, cold otherwise (no handoff proof
/// stands behind it). A run that was not restored by another process has none.
pub(crate) fn restart_fact(
    restored_by_other_process: bool,
    consumed: Option<&ConsumedToolEvidence>,
    adopted: Option<RestartOrigin>,
) -> Option<BoundaryFact> {
    match (consumed, adopted) {
        (Some(consumed), _) if consumed.cold => Some(BoundaryFact::Cold(consumed.fact.clone())),
        (Some(consumed), _) => Some(BoundaryFact::Planned(consumed.fact.clone())),
        (None, _) if !restored_by_other_process => None,
        (None, Some(RestartOrigin::Planned)) => Some(BoundaryFact::Planned(RestartFact::default())),
        (None, _) => Some(BoundaryFact::Cold(RestartFact::default())),
    }
}

/// Facts declared since the last attempt, one per kind (the latest wins), and the handle
/// built from them for the attempt in flight.
#[derive(Debug, Default)]
pub(crate) struct PendingBoundary {
    id: Option<String>,
    restart: Option<BoundaryFact>,
    seal: Option<BoundaryFact>,
    compaction: Option<BoundaryFact>,
    member: Option<BoundaryFact>,
    live: Option<SdkBoundary>,
}

impl PendingBoundary {
    /// Declares a fact. A fact of a kind already declared replaces it; a planned and a cold
    /// restart replace each other. A member fact with no identity names no member and is
    /// not a fact.
    pub(crate) fn declare(&mut self, fact: BoundaryFact) {
        let slot = match &fact {
            BoundaryFact::Planned(_) | BoundaryFact::Cold(_) => &mut self.restart,
            BoundaryFact::Seal { .. } => &mut self.seal,
            BoundaryFact::Compaction { .. } => &mut self.compaction,
            BoundaryFact::Member { to } if to.is_empty() => return,
            BoundaryFact::Member { .. } => &mut self.member,
        };
        *slot = Some(fact);
        // A declaration that no attempt has seen is rebuilt from the new facts.
        self.live = None;
    }

    /// Declares what committing `marks` established: a compaction (named by its checkpoint)
    /// and a move to a role-chain member. Other marks are not boundary facts.
    pub(crate) fn declare_committed(&mut self, marks: &CacheMarks, checkpoint: Option<String>) {
        if marks.compaction
            && let Some(checkpoint) = checkpoint
        {
            self.declare(BoundaryFact::Compaction { checkpoint });
        }
        if marks.role_chain
            && let Some(to) = marks.role_chain_destination.clone()
        {
            self.declare(BoundaryFact::Member { to });
        }
    }

    /// Declares what a restored run carries: its restart (see [`restart_fact`]), a seal on a
    /// tool wait, and the facts its saved marks still hold.
    pub(crate) fn declare_restored(
        &mut self,
        restart: Option<BoundaryFact>,
        sealed_calls: Vec<String>,
        marks: &CacheMarks,
        checkpoint: Option<String>,
    ) {
        if let Some(restart) = restart {
            self.declare(restart);
        }
        if !sealed_calls.is_empty() {
            self.declare(BoundaryFact::Seal {
                calls: sealed_calls,
            });
        }
        self.declare_committed(marks, checkpoint);
    }

    fn facts(&self) -> Vec<BoundaryFact> {
        [&self.restart, &self.seal, &self.compaction, &self.member]
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }

    /// The kinds currently declared, in the order a boundary lists them.
    #[cfg(test)]
    pub(crate) fn kinds(&self) -> Vec<providers::sdk_boundary::BoundaryFactKind> {
        self.facts().iter().map(BoundaryFact::kind).collect()
    }

    /// The declaration for the attempt about to be made, `None` when nothing is declared.
    /// A declaration an earlier attempt already used is dropped first, so only facts
    /// declared since then can describe this one.
    pub(crate) fn handle(&mut self, run_id: &str) -> Option<SdkBoundary> {
        self.settle();
        let facts = self.facts();
        if facts.is_empty() {
            return None;
        }
        if self.live.is_none() {
            let id = self
                .id
                .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
                .clone();
            match SdkBoundary::new(id, run_id, facts) {
                Ok(boundary) => self.live = Some(boundary),
                Err(error) => {
                    tracing::warn!(%error, run = run_id, "the SDK continuation boundary was not declared");
                    return None;
                }
            }
        }
        self.live.clone()
    }

    /// Ends the declaration once an attempt was built for it, whatever became of that attempt
    /// (a failed attempt must not hand it to a retry, and the next ordinary request carries
    /// nothing). Before that the facts keep waiting: a request that never reached the
    /// provider (a model switch that moved the route first) describes nothing yet.
    pub(crate) fn settle(&mut self) {
        if self.live.as_ref().is_some_and(SdkBoundary::attempted) {
            *self = Self::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use providers::sdk_boundary::BoundaryFactKind;

    fn cold() -> BoundaryFact {
        BoundaryFact::Cold(RestartFact::default())
    }

    // Given: facts declared in any order, with a later fact of an earlier kind
    // When: a handle is made
    // Then: it lists one fact per kind in the fixed order, the latest replacing the earlier
    #[test]
    fn facts_are_one_per_kind_in_a_fixed_order() {
        let mut pending = PendingBoundary::default();
        assert!(pending.handle("run-1").is_none());
        pending.declare(BoundaryFact::Member { to: "a".into() });
        pending.declare(BoundaryFact::Planned(RestartFact::default()));
        pending.declare(cold());
        pending.declare(BoundaryFact::Member { to: "b".into() });
        pending.declare(BoundaryFact::Member { to: String::new() });
        assert_eq!(
            pending.kinds(),
            [BoundaryFactKind::Cold, BoundaryFactKind::Member]
        );
        let handle = pending.handle("run-1").unwrap();
        assert_eq!(handle.member(), Some("b"));
        assert_eq!(handle.run_id(), "run-1");
    }

    // Given: a handle no attempt used (the model switch moved the route first)
    // When: a fact is declared and a handle made again
    // Then: the same boundary identity now lists the new fact
    #[test]
    fn an_unused_declaration_keeps_waiting_and_gains_facts() {
        let mut pending = PendingBoundary::default();
        pending.declare(cold());
        let first = pending.handle("run-1").unwrap();
        pending.declare(BoundaryFact::Member { to: "m".into() });
        let second = pending.handle("run-1").unwrap();
        assert_eq!(first.id(), second.id());
        assert_eq!(second.kinds().len(), 2);
        assert!(!second.attempted());
    }

    // Given: a declaration an attempt used, whether or not that attempt succeeded
    // When: the next request asks for one
    // Then: nothing is carried until a new fact is declared, under a new identity
    #[test]
    fn a_used_declaration_is_gone_for_the_next_request() {
        let mut pending = PendingBoundary::default();
        pending.declare(cold());
        let first = pending.handle("run-1").unwrap();
        first.offer("run-1", "m", true).unwrap();
        assert!(pending.handle("run-1").is_none(), "the next request");
        pending.declare(BoundaryFact::Compaction {
            checkpoint: "cp".into(),
        });
        let next = pending.handle("run-1").unwrap();
        assert_ne!(next.id(), first.id());
        assert_eq!(next.kinds(), [BoundaryFactKind::Compaction]);
    }

    // Given: committed marks of a compaction and of a role-chain move, and others
    // When: they are declared
    // Then: only the compaction (with its checkpoint) and the member become facts
    #[test]
    fn committed_marks_become_compaction_and_member_facts_only() {
        let mut pending = PendingBoundary::default();
        pending.declare_committed(&CacheMarks::user_selection(), Some("cp".into()));
        pending.declare_committed(&CacheMarks::other_switch(), None);
        assert!(pending.kinds().is_empty());
        pending.declare_committed(&CacheMarks::compaction(), None);
        assert!(
            pending.kinds().is_empty(),
            "a compaction without a checkpoint names nothing"
        );
        pending.declare_committed(&CacheMarks::compaction(), Some("cp".into()));
        pending.declare_committed(&CacheMarks::role_chain(Some("m".into())), None);
        assert_eq!(
            pending.facts(),
            [
                BoundaryFact::Compaction {
                    checkpoint: "cp".into()
                },
                BoundaryFact::Member { to: "m".into() }
            ]
        );
    }

    // Given: a restored run
    // When: the restart was planned, cold, or unproven, and a wait was sealed
    // Then: each is a distinct fact; a run restored with nothing declares nothing
    #[test]
    fn a_restored_run_declares_planned_cold_and_seal() {
        let planned = ConsumedToolEvidence {
            cold: false,
            fact: RestartFact {
                new_build: Some("new".into()),
                ..RestartFact::default()
            },
        };
        let cold_evidence = ConsumedToolEvidence {
            cold: true,
            fact: RestartFact::default(),
        };
        let marks = CacheMarks::default();
        let kinds = |consumed: Option<&ConsumedToolEvidence>,
                     other_process,
                     adopted,
                     calls: Vec<String>| {
            let mut pending = PendingBoundary::default();
            pending.declare_restored(
                restart_fact(other_process, consumed, adopted),
                calls,
                &marks,
                None,
            );
            pending.kinds()
        };
        assert_eq!(
            kinds(Some(&planned), true, None, vec![]),
            [BoundaryFactKind::Planned]
        );
        assert_eq!(
            kinds(
                Some(&cold_evidence),
                true,
                Some(RestartOrigin::Planned),
                vec![]
            ),
            [BoundaryFactKind::Cold]
        );
        assert_eq!(
            kinds(None, true, Some(RestartOrigin::Planned), vec![]),
            [BoundaryFactKind::Planned],
            "an adopted handoff with an unchanged catalog is still a planned restart"
        );
        assert_eq!(
            kinds(None, true, Some(RestartOrigin::Cold), vec![]),
            [BoundaryFactKind::Cold]
        );
        assert_eq!(kinds(None, true, None, vec![]), [BoundaryFactKind::Cold]);
        assert_eq!(
            kinds(None, true, None, vec!["call-1".into()]),
            [BoundaryFactKind::Cold, BoundaryFactKind::Seal]
        );
        assert!(
            kinds(None, false, Some(RestartOrigin::Cold), vec![]).is_empty(),
            "a run this process did not restore declares no restart"
        );
    }
}
