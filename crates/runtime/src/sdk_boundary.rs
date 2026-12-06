//! The run's pending continuation boundary for the Claude Agent SDK backend: the facts the
//! runtime has established since the last request, declared as one
//! [`providers::sdk_boundary::SdkBoundary`] for the next attempt.
//!
//! This only carries facts to the request they describe. No continuation path hangs on it:
//! the SDK client still refuses everything it refused before.

use std::collections::BTreeMap;

use crate::RunId;
use providers::{
    cache_observation::CacheMarks,
    sdk_boundary::{BoundaryFact, RestartFact, SdkBoundary},
};

/// How this process came to activate a run it restored by a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartOrigin {
    Planned,
    Cold,
}

/// A restart that activated a run: how, and the builds of the adopted restart transaction (the
/// one that stopped the run, and the one this process adopted it as). A build the transaction
/// does not name is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Activation {
    pub origin: RestartOrigin,
    pub old_build: Option<String>,
    pub new_build: Option<String>,
}

/// The restarts this process activated runs by, until each run's first loop takes its own.
/// An entry belongs to one activation (its incarnation) and is handed over once.
#[derive(Debug, Default)]
pub(crate) struct ActivatedRestarts {
    runs: BTreeMap<RunId, (String, Activation)>,
}

impl ActivatedRestarts {
    pub(crate) fn note(
        &mut self,
        runs: impl IntoIterator<Item = (RunId, String)>,
        activation: &Activation,
    ) {
        for (run, incarnation) in runs {
            self.runs.insert(run, (incarnation, activation.clone()));
        }
    }

    /// The activation noted for `run`'s `incarnation`. The entry is gone afterwards, and an
    /// entry of another incarnation is dropped without being handed out.
    pub(crate) fn take(&mut self, run: RunId, incarnation: &str) -> Option<Activation> {
        let (noted, activation) = self.runs.remove(&run)?;
        (noted == incarnation).then_some(activation)
    }
}

/// The restart fact of a run activated by a restart: what the restart's consumed tool evidence
/// recorded when it consumed any (a changed catalog), and the builds of the adopted transaction
/// where the evidence names none (an unchanged catalog consumes no evidence).
pub(crate) fn restart_fact(
    activation: Option<&Activation>,
    consumed: Option<&RestartFact>,
) -> Option<BoundaryFact> {
    let activation = activation?;
    let mut fact = consumed.cloned().unwrap_or_default();
    if fact.old_build.is_none() {
        fact.old_build.clone_from(&activation.old_build);
    }
    if fact.new_build.is_none() {
        fact.new_build.clone_from(&activation.new_build);
    }
    Some(match activation.origin {
        RestartOrigin::Planned => BoundaryFact::Planned(fact),
        RestartOrigin::Cold => BoundaryFact::Cold(fact),
    })
}

impl crate::agent_loop::LoopState {
    /// Declares what a restored run carries into its first request: the restart that activated
    /// it (once: a later loop of the run declares none), a seal on a tool wait, and the facts
    /// its saved marks still hold.
    pub(crate) fn declare_restored_sdk_boundary(&mut self) {
        let run = self.task.run_id;
        let (activation, consumed) = match self.runtime() {
            Some(runtime) => (
                runtime.take_activated_restart(run),
                runtime
                    .shared
                    .handoff_tool_runs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&run)
                    .cloned(),
            ),
            None => (None, None),
        };
        let marks = self.cache_observation.pending_marks();
        let checkpoint = self
            .context
            .checkpoints()
            .last()
            .map(|checkpoint| checkpoint.id.clone());
        let sealed = self
            .recovery_waits
            .iter()
            .map(|wait| wait.tool_call_id.clone())
            .collect();
        self.sdk_boundary.declare_restored(
            restart_fact(activation.as_ref(), consumed.as_ref()),
            sealed,
            &marks,
            checkpoint,
        );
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
    /// The identity the next boundary is declared under, fixed now so that what is staged for it
    /// before the host commits and the request that follows it name the same boundary.
    pub(crate) fn reserve_id(&mut self) -> String {
        self.id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone()
    }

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

    /// The restart that activated the run and the seal on its tool wait, when it carries both:
    /// the evidence of a restart whose wait has ended (ADR 0048 b2 5a). One of them alone is
    /// not.
    pub(crate) fn sealed_restart(&self) -> Option<Vec<BoundaryFact>> {
        Some(vec![self.restart.clone()?, self.seal.clone()?])
    }

    /// The restart that activated the run, when it is the only fact declared: a run restored
    /// idle, whose saved SDK record may be one only a host summary can replace (ADR 0048 b2 3b).
    /// A seal, a compaction or a member beside it is another case with its own rules.
    pub(crate) fn lone_restart(&self) -> Option<BoundaryFact> {
        match self.facts().as_slice() {
            [fact @ (BoundaryFact::Planned(_) | BoundaryFact::Cold(_))] => Some(fact.clone()),
            _ => None,
        }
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

    // Given: a run activated by a restart, with and without consumed tool evidence
    // When: its restart is declared
    // Then: the origin alone decides planned or cold, the evidence keeps its own builds and the
    // adopted transaction supplies them otherwise,
    // a run no activation named declares nothing, and an activation is handed over once and
    // only to its own incarnation
    #[test]
    fn a_restart_fact_comes_from_the_runs_own_activation_and_only_once() {
        let activation = |origin| Activation {
            origin,
            old_build: Some("old-build".into()),
            new_build: Some("new-build".into()),
        };
        let planned = activation(RestartOrigin::Planned);
        let cold = activation(RestartOrigin::Cold);
        let builds = RestartFact {
            old_build: Some("old-build".into()),
            new_build: Some("new-build".into()),
            ..RestartFact::default()
        };
        // The evidence of a changed catalog names its own builds and keeps them.
        let changed = RestartFact {
            old_build: Some("evidence-old".into()),
            new_build: Some("evidence-new".into()),
            old_catalog: Some("a".into()),
            ..RestartFact::default()
        };
        assert_eq!(
            restart_fact(Some(&planned), Some(&changed)),
            Some(BoundaryFact::Planned(changed.clone()))
        );
        assert_eq!(
            restart_fact(Some(&cold), Some(&changed)),
            Some(BoundaryFact::Cold(changed))
        );
        // An unchanged catalog consumes no evidence: still a restart, under the adopted builds.
        assert_eq!(
            restart_fact(Some(&planned), None),
            Some(BoundaryFact::Planned(builds.clone()))
        );
        assert_eq!(
            restart_fact(Some(&cold), None),
            Some(BoundaryFact::Cold(builds))
        );
        // A transaction that names no build leaves them unknown, never invented.
        let unnamed = Activation {
            origin: RestartOrigin::Cold,
            old_build: None,
            new_build: None,
        };
        assert_eq!(
            restart_fact(Some(&unnamed), None),
            Some(BoundaryFact::Cold(RestartFact::default()))
        );
        assert_eq!(restart_fact(None, Some(&RestartFact::default())), None);

        let (a, b) = (RunId::new(1), RunId::new(2));
        let mut activated = ActivatedRestarts::default();
        activated.note([(a, "inc-1".into())], &planned);
        assert_eq!(activated.take(b, "inc-1"), None, "b was not activated");
        assert_eq!(activated.take(a, "inc-1"), Some(planned));
        assert_eq!(activated.take(a, "inc-1"), None, "handed over once");
        activated.note([(a, "inc-1".into())], &cold);
        assert_eq!(activated.take(a, "inc-2"), None, "another incarnation");
        assert_eq!(activated.take(a, "inc-1"), None, "and the entry is gone");
    }

    // Given: marks and a checkpoint of a restored run, and a wait it was sealed on
    // When: they are declared without a restart
    // Then: a seal is a fact of its own and no restart is invented
    #[test]
    fn a_seal_is_declared_without_a_restart() {
        let mut pending = PendingBoundary::default();
        pending.declare_restored(None, vec!["call-1".into()], &CacheMarks::default(), None);
        assert_eq!(pending.kinds(), [BoundaryFactKind::Seal]);
    }
}
