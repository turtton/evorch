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
    sdk_boundary::{BoundaryFact, RestartFact, SdkBoundary, StopPoint},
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
    /// The safe point the run's saved checkpoint names, for the run this entry belongs to (the
    /// adopted capture's own record, not the run's history).
    pub stopped_at: Option<crate::checkpoint::CheckpointBoundary>,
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
        runs: impl IntoIterator<Item = (RunId, String, Option<crate::checkpoint::CheckpointBoundary>)>,
        activation: &Activation,
    ) {
        for (run, incarnation, stopped_at) in runs {
            self.runs.insert(
                run,
                (
                    incarnation,
                    Activation {
                        stopped_at,
                        ..activation.clone()
                    },
                ),
            );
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

/// The tool batch a run restarted from a safe point stopped after, when the host holds a result
/// for every call of it and the SDK session can therefore not have received them (b2 plan, U3).
///
/// The safe point is the saved checkpoint's own name and only these two leave a finished batch
/// as the last thing of the history. The name is not the evidence: the batch is the last
/// assistant message that calls tools, and each of its calls must have a result after it. What
/// else must hold (the record's calls are these, in this order, and the history is the one the
/// record confirmed) is the SDK client's judgement, which refuses anything else before anything is
/// sent. A run with no such batch (a wait that is still open, an outcome the host does not know,
/// a turn that ended) is not this case and is left to the judgement it had.
fn completed_batch(
    stopped_at: crate::checkpoint::CheckpointBoundary,
    messages: &[providers::Message],
    no_open_wait: bool,
) -> Option<BoundaryFact> {
    use crate::checkpoint::CheckpointBoundary;
    let stopped_at = match stopped_at {
        CheckpointBoundary::ToolsApplied => StopPoint::ToolsApplied,
        CheckpointBoundary::BeforeModelRequest => StopPoint::BeforeModelRequest,
        _ => return None,
    };
    if !no_open_wait {
        return None;
    }
    last_batch_calls(messages).map(|calls| BoundaryFact::CompletedBatch { calls, stopped_at })
}

/// The calls, in order, of the last assistant message of `messages`, when it calls tools and
/// every one of them has a result after it.
pub(crate) fn last_batch_calls(messages: &[providers::Message]) -> Option<Vec<String>> {
    let at = messages
        .iter()
        .rposition(|message| message.role == providers::Role::Assistant)?;
    let calls: Vec<String> = messages[at]
        .content
        .iter()
        .filter_map(|block| match block {
            providers::ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let answered: std::collections::HashSet<&str> = messages[at + 1..]
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            providers::ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    (!calls.is_empty() && calls.iter().all(|call| answered.contains(call.as_str())))
        .then_some(calls)
}

/// [`completed_batch`] of a run no restart activated: for a user's wake, or a parent's send to
/// its child, whose consumed restart intent proves it stopped right after applying the batch, and
/// for a parent's send without that proof ([`crate::sdk_entry`]).
fn unactivated_completed_batch(
    activated: bool,
    wake: crate::sdk_entry::Wake,
    safe_stop: Option<StopPoint>,
    messages: &[providers::Message],
    no_open_wait: bool,
) -> Option<BoundaryFact> {
    use crate::sdk_entry::Wake;
    let stopped_at = safe_stop?;
    let admitted = match stopped_at {
        StopPoint::ToolsApplied => matches!(wake, Wake::Human | Wake::ParentSend),
        StopPoint::Unknown => wake == Wake::ParentSend,
        StopPoint::BeforeModelRequest => false,
    };
    if activated || !admitted || !no_open_wait {
        return None;
    }
    last_batch_calls(messages).map(|calls| BoundaryFact::CompletedBatch { calls, stopped_at })
}

/// The facts a refused restart summary kept for the run, unless a restart activated the run: an
/// activation names the restart itself, and the held facts are never looked up beside it.
fn held_facts_unless_activated(
    activated: bool,
    held: impl FnOnce() -> Option<Vec<BoundaryFact>>,
) -> Option<Vec<BoundaryFact>> {
    if activated { None } else { held() }
}

/// #2358: the calls of the completed batch a restore of this very run carries into its first
/// request without proof that they never reached the old session: no restart activated it, the
/// restart intent the restore consumed does not prove `ToolsApplied` for the snapshot restored
/// (`restore == Some(false)`), no summary of this restore names the batch, no refused summary of
/// this core holds facts for it, no mark of this very batch is kept yet, no wait is open, and the
/// run holds an SDK session record those results could have reached.
#[allow(clippy::too_many_arguments)]
fn unproven_restored_batch(
    restore: Option<bool>,
    activated: bool,
    unactivated: Option<&BoundaryFact>,
    held: bool,
    existing: Option<&[String]>,
    no_open_wait: bool,
    messages: &[providers::Message],
    holds_session: impl FnOnce() -> bool,
) -> Option<Vec<String>> {
    if restore != Some(false) || activated || unactivated.is_some() || held || !no_open_wait {
        return None;
    }
    let calls = last_batch_calls(messages)?;
    // A mark of this very batch is kept as it is; one of another batch does not stand for it.
    if existing == Some(calls.as_slice()) {
        return None;
    }
    holds_session().then_some(calls)
}

/// Whether `run` holds an SDK session the results of a batch could have reached.
fn holds_old_session(run: RunId) -> bool {
    session_probe_holds(
        run,
        providers::provider::claude_agent_sdk::holds_session_record(&run.to_string()),
    )
}

/// A probe that fails is never "none".
fn session_probe_holds<E: std::fmt::Display>(run: RunId, probe: Result<bool, E>) -> bool {
    probe.unwrap_or_else(|error| {
        tracing::warn!(%run, %error, "the SDK session record could not be probed; the batch is marked");
        true
    })
}

impl crate::agent_loop::LoopState {
    /// Declares what a restored run carries into its first request: the restart that activated
    /// it (once: a later loop of the run declares none), a seal on a tool wait, and the facts
    /// its saved marks still hold.
    ///
    /// `restore` is `Some` only for a restore of this very run: whether the restart intent that
    /// restore consumed proves `ToolsApplied` for the snapshot restored.
    pub(crate) fn declare_restored_sdk_boundary(&mut self, restore: Option<bool>) {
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
        // A batch continued without proof that its results never reached the old session is never
        // a restart activation's to summarize (ADR 0048, case (2)).
        let completed = activation
            .as_ref()
            .and_then(|activation| {
                completed_batch(
                    activation.stopped_at?,
                    &self.context.messages,
                    self.recovery_waits.is_empty(),
                )
            })
            .filter(|fact| {
                !matches!(fact, BoundaryFact::CompletedBatch { calls, .. }
                    if self.sdk_batch_return_unknown.as_ref() == Some(calls))
            });
        self.unactivated_batch = unactivated_completed_batch(
            activation.is_some(),
            self.sdk_wake,
            self.sdk_safe_stop,
            &self.context.messages,
            self.recovery_waits.is_empty(),
        );
        // Marked before the summary and before any safe point of this loop can save the run.
        if let Some(BoundaryFact::CompletedBatch {
            calls,
            stopped_at: StopPoint::Unknown,
        }) = &self.unactivated_batch
        {
            self.sdk_batch_return_unknown = Some(calls.clone());
        }
        // A run no restart activated and whose summary this core refused for its old session's stop
        // re-enters with the facts that refusal kept (an activation is handed over once and never
        // again, so a retry has nothing else to carry them).
        let held = held_facts_unless_activated(activation.is_some(), || {
            providers::provider::claude_agent_sdk::held_restart(&run.to_string())
        });
        // #2358: marked like the unproven summary above, without gaining any summary.
        if let Some(calls) = unproven_restored_batch(
            restore,
            activation.is_some(),
            self.unactivated_batch.as_ref(),
            held.is_some(),
            self.sdk_batch_return_unknown.as_deref(),
            self.recovery_waits.is_empty(),
            &self.context.messages,
            || holds_old_session(run),
        ) {
            self.sdk_batch_return_unknown = Some(calls);
        }
        self.sdk_boundary.declare_restored(
            restart_fact(activation.as_ref(), consumed.as_ref()),
            sealed,
            completed,
            &marks,
            checkpoint,
        );
        if let Some(facts) = held {
            self.sdk_boundary.declare_held(facts);
        }
    }
}

/// Facts declared since the last attempt, one per kind (the latest wins), and the handle
/// built from them for the attempt in flight.
#[derive(Debug, Default)]
pub(crate) struct PendingBoundary {
    id: Option<String>,
    restart: Option<BoundaryFact>,
    seal: Option<BoundaryFact>,
    batch: Option<BoundaryFact>,
    compaction: Option<BoundaryFact>,
    member: Option<BoundaryFact>,
    /// The catalog evidence of a run restored without an activation. It has a slot of its own that
    /// is read only for the facts of the boundary, so no restart, seal or batch accessor can
    /// return it, and it is never declared beside another fact.
    restored: Option<BoundaryFact>,
    /// The facts were carried over from a refused restart summary (see [`Self::declare_held`]).
    held: bool,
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
        // An unactivated restore is only asked about and staged with its compaction; it is
        // never a declaration of the run. Neither is a finished run's continuation: it is staged
        // with its compaction, and the request that follows is an ordinary one.
        if matches!(
            fact,
            BoundaryFact::Unactivated { .. } | BoundaryFact::Finished(_)
        ) {
            return;
        }
        // A restored run's evidence stands alone: it is declared only while nothing else is, and
        // any other fact declared later or earlier replaces it.
        if matches!(fact, BoundaryFact::Restored(_)) {
            if self.restart.is_some()
                || self.seal.is_some()
                || self.batch.is_some()
                || self.compaction.is_some()
                || self.member.is_some()
            {
                return;
            }
            self.restored = Some(fact);
            self.live = None;
            return;
        }
        if matches!(&fact, BoundaryFact::Member { to } if to.is_empty()) {
            return;
        }
        self.restored = None;
        let slot = match &fact {
            BoundaryFact::Restored(_)
            | BoundaryFact::Unactivated { .. }
            | BoundaryFact::Finished(_) => {
                unreachable!("declared above")
            }
            BoundaryFact::Planned(_) | BoundaryFact::Cold(_) => &mut self.restart,
            BoundaryFact::Seal { .. } => &mut self.seal,
            BoundaryFact::CompletedBatch { .. } => &mut self.batch,
            BoundaryFact::Compaction { .. } => &mut self.compaction,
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
        completed: Option<BoundaryFact>,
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
        if let Some(completed) = completed {
            self.declare(completed);
        }
        self.declare_committed(marks, checkpoint);
    }

    /// Declares the facts a refused restart summary kept for the run, after what the restore
    /// itself declared: they stand where the activation would have, and the run's seal and batch
    /// are theirs again.
    pub(crate) fn declare_held(&mut self, facts: Vec<BoundaryFact>) {
        for fact in facts {
            self.declare(fact);
        }
        self.held = true;
    }

    /// [`Self::sealed_restart`] for facts that were carried over from a refused summary only.
    pub(crate) fn held_sealed_restart(&self) -> Option<Vec<BoundaryFact>> {
        self.held.then(|| self.sealed_restart()).flatten()
    }

    /// The restart that activated the run and the seal on its tool wait, when it carries both:
    /// the evidence of a restart whose wait has ended (ADR 0048 b2 5a). One of them alone is
    /// not.
    pub(crate) fn sealed_restart(&self) -> Option<Vec<BoundaryFact>> {
        Some(vec![self.restart.clone()?, self.seal.clone()?])
    }

    /// Whether no fact is declared at all: the run's next request carries nothing a restore
    /// established (no restart, seal, batch, compaction, member or restored evidence).
    pub(crate) fn is_empty(&self) -> bool {
        self.facts().is_empty()
    }

    /// Whether a planned or cold restart activated the run (a fact of its own, never the
    /// restored evidence).
    pub(crate) fn has_restart(&self) -> bool {
        self.restart.is_some()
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

    /// The restart that activated the run and the tool batch it stopped after, when it carries
    /// both and nothing else: a run restarted from a safe point whose finished batch the SDK
    /// session never received (ADR 0048 b2 5c-U). A compaction or a member beside them is another
    /// case with its own rules.
    pub(crate) fn completed_restart(&self) -> Option<Vec<BoundaryFact>> {
        match self.facts().as_slice() {
            [
                restart @ (BoundaryFact::Planned(_) | BoundaryFact::Cold(_)),
                batch @ BoundaryFact::CompletedBatch { .. },
            ] => Some(vec![restart.clone(), batch.clone()]),
            _ => None,
        }
    }

    fn facts(&self) -> Vec<BoundaryFact> {
        [
            &self.restart,
            &self.seal,
            &self.batch,
            &self.compaction,
            &self.member,
            &self.restored,
        ]
        .into_iter()
        .flatten()
        .cloned()
        .collect()
    }

    /// Whether the run carries the completed batch of a refused summary of a run no restart
    /// activated, and nothing else.
    pub(crate) fn held_batch_only(&self) -> bool {
        self.held
            && matches!(
                self.facts().as_slice(),
                [BoundaryFact::CompletedBatch { .. }]
            )
    }

    /// The batch [`Self::held_batch_only`] names, taken so that it is summarized once.
    pub(crate) fn take_held_batch(&mut self) -> Option<BoundaryFact> {
        if !self.held_batch_only() {
            return None;
        }
        self.held = false;
        self.batch.take()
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

    // Given: an unactivated restore fact, which is built to ask and to stage and never declared
    // When: it is declared, alone and beside other facts
    // Then: nothing changes, and the declaration is empty only while no real fact stands
    #[test]
    fn an_unactivated_restore_is_never_declared() {
        let unactivated = BoundaryFact::Unactivated {
            restart: RestartFact::default(),
            evidence: None,
        };
        let mut pending = PendingBoundary::default();
        assert!(pending.is_empty());
        pending.declare(unactivated.clone());
        assert!(pending.is_empty());
        assert!(pending.handle("run-1").is_none());
        pending.declare(cold());
        pending.declare(unactivated);
        assert!(!pending.is_empty());
        assert_eq!(pending.kinds(), [BoundaryFactKind::Cold]);
    }

    // Given: the facts a refused restart summary kept (a restart alone, with a finished batch, with
    //        a seal), declared for a run no restart activated
    // When: the run's loop asks which entry it is at
    // Then: it is at the entry those facts name (the run's own seal and batch are theirs again);
    //       without held facts the same run is at none of them
    #[test]
    fn held_facts_return_a_loop_without_activation_to_its_entry() {
        let batch = BoundaryFact::CompletedBatch {
            calls: vec!["call-1".into()],
            stopped_at: providers::sdk_boundary::StopPoint::ToolsApplied,
        };
        let seal = BoundaryFact::Seal {
            calls: vec!["call-1".into()],
        };

        let mut alone = PendingBoundary::default();
        alone.declare_held(vec![cold()]);
        assert_eq!(alone.lone_restart(), Some(cold()));
        assert_eq!(alone.held_sealed_restart(), None);

        let mut finished = PendingBoundary::default();
        finished.declare_held(vec![cold(), batch.clone()]);
        assert_eq!(finished.completed_restart(), Some(vec![cold(), batch]));
        assert_eq!(finished.held_sealed_restart(), None);

        let mut sealed = PendingBoundary::default();
        sealed.declare_held(vec![cold(), seal.clone()]);
        assert_eq!(
            sealed.held_sealed_restart(),
            Some(vec![cold(), seal.clone()])
        );

        let mut not_held = PendingBoundary::default();
        not_held.declare(cold());
        not_held.declare(seal);
        assert!(not_held.sealed_restart().is_some());
        assert_eq!(not_held.held_sealed_restart(), None, "only held facts");
    }

    // Given: a run a restart activated and a run no restart activated
    // When: the facts a refusal held are looked up for each
    // Then: an activation wins: nothing is looked up beside it
    #[test]
    fn an_activation_wins_over_held_facts() {
        let looked_up = std::cell::Cell::new(0);
        let held = || {
            looked_up.set(looked_up.get() + 1);
            Some(vec![cold()])
        };
        assert_eq!(held_facts_unless_activated(true, held), None);
        assert_eq!(looked_up.get(), 0);
        assert_eq!(held_facts_unless_activated(false, held), Some(vec![cold()]));
        assert_eq!(looked_up.get(), 1);
    }

    // Given: a refusal whose hold kept an unactivated restore (which a boundary never declares)
    // When: it is declared as held facts
    // Then: nothing is declared and no entry is named: the run goes back through its probe
    #[test]
    fn unactivated_is_never_held() {
        let mut pending = PendingBoundary::default();
        pending.declare_held(vec![BoundaryFact::Unactivated {
            restart: RestartFact::default(),
            evidence: None,
        }]);
        assert!(pending.is_empty());
        assert_eq!(pending.held_sealed_restart(), None);
        assert_eq!(pending.lone_restart(), None);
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

    // Given: a history ending in an answered tool call, for a user's wake or a parent's send that
    //        proved the run stopped right after applying it, or a parent's send with nothing proven
    // When: the batch of a run no restart activated is taken from it, and again with one of the
    //       conditions missing
    // Then: only all of them together give the batch; the unproven one is the parent's alone
    #[test]
    fn an_unactivated_batch_needs_a_proven_wake() {
        use crate::sdk_entry::Wake;
        use providers::sdk_boundary::StopPoint::{BeforeModelRequest, ToolsApplied, Unknown};
        let message = |role, block| providers::Message {
            role,
            content: vec![block],
        };
        let history = vec![
            message(
                providers::Role::Assistant,
                providers::ContentBlock::ToolUse {
                    id: "call-1".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                },
            ),
            message(
                providers::Role::User,
                providers::ContentBlock::ToolResult {
                    tool_call_id: "call-1".into(),
                    content: vec![],
                    is_error: false,
                },
            ),
        ];
        let take = |activated, wake, safe_stop, messages, no_open_wait| {
            unactivated_completed_batch(activated, wake, safe_stop, messages, no_open_wait)
        };
        let proven = Some(ToolsApplied);

        for wake in [Wake::Human, Wake::ParentSend] {
            assert_eq!(
                take(false, wake, proven, &history, true),
                Some(BoundaryFact::CompletedBatch {
                    calls: vec!["call-1".into()],
                    stopped_at: ToolsApplied,
                })
            );
            assert_eq!(take(true, wake, proven, &history, true), None);
        }
        assert_eq!(
            take(false, Wake::ParentSend, Some(Unknown), &history, true),
            Some(BoundaryFact::CompletedBatch {
                calls: vec!["call-1".into()],
                stopped_at: Unknown,
            })
        );
        for (activated, wake) in [
            (false, Wake::Human),
            (false, Wake::Other),
            (true, Wake::ParentSend),
        ] {
            assert_eq!(
                take(activated, wake, Some(Unknown), &history, true),
                None,
                "{activated} {wake:?}"
            );
        }
        assert_eq!(
            take(false, Wake::ParentSend, Some(Unknown), &history[..1], true),
            None
        );
        assert_eq!(last_batch_calls(&history), Some(vec!["call-1".to_owned()]));
        assert_eq!(last_batch_calls(&history[..1]), None);
        assert_eq!(take(false, Wake::Other, proven, &history, true), None);
        assert_eq!(take(false, Wake::Human, None, &history, true), None);
        assert_eq!(
            take(false, Wake::Human, Some(BeforeModelRequest), &history, true),
            None
        );
        assert_eq!(take(false, Wake::Human, proven, &history, false), None);
        assert_eq!(take(false, Wake::Human, proven, &history[..1], true), None);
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
            stopped_at: None,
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
            stopped_at: None,
        };
        assert_eq!(
            restart_fact(Some(&unnamed), None),
            Some(BoundaryFact::Cold(RestartFact::default()))
        );
        assert_eq!(restart_fact(None, Some(&RestartFact::default())), None);

        let (a, b) = (RunId::new(1), RunId::new(2));
        let mut activated = ActivatedRestarts::default();
        activated.note([(a, "inc-1".into(), None)], &planned);
        assert_eq!(activated.take(b, "inc-1"), None, "b was not activated");
        assert_eq!(activated.take(a, "inc-1"), Some(planned));
        assert_eq!(activated.take(a, "inc-1"), None, "handed over once");
        activated.note([(a, "inc-1".into(), None)], &cold);
        assert_eq!(activated.take(a, "inc-2"), None, "another incarnation");
        assert_eq!(activated.take(a, "inc-1"), None, "and the entry is gone");
    }

    // Given: marks and a checkpoint of a restored run, and a wait it was sealed on
    // When: they are declared without a restart
    // Then: a seal is a fact of its own and no restart is invented
    #[test]
    fn a_seal_is_declared_without_a_restart() {
        let mut pending = PendingBoundary::default();
        pending.declare_restored(
            None,
            vec!["call-1".into()],
            None,
            &CacheMarks::default(),
            None,
        );
        assert_eq!(pending.kinds(), [BoundaryFactKind::Seal]);
    }

    // Given: the restore of a run whose history ends in a completed batch, with each condition of
    //        the mark met or not
    // When: it is asked which calls to mark
    // Then: only a restore of this run without the proof marks them, when nothing else names the
    //       batch, no wait is open and a session record is held; a mark of another batch does not
    //       stand for this one, and the record is not probed once the answer is already no
    #[test]
    fn a_restored_batch_is_marked_unless_its_consumed_intent_proves_it_applied() {
        let messages = batch_messages(&["call-1"], &["call-1"]);
        let named = BoundaryFact::CompletedBatch {
            calls: vec!["call-1".into()],
            stopped_at: providers::sdk_boundary::StopPoint::ToolsApplied,
        };
        let same = vec!["call-1".to_owned()];
        let other = vec!["call-9".to_owned()];
        let marked = Some(same.clone());
        let unprobed = || -> bool { panic!("the session record was probed") };

        let unproven = Some(false);
        assert_eq!(
            unproven_restored_batch(unproven, false, None, false, None, true, &messages, || true),
            marked
        );
        assert_eq!(
            unproven_restored_batch(
                unproven,
                false,
                None,
                false,
                Some(other.as_slice()),
                true,
                &messages,
                || true
            ),
            marked,
            "a mark of another batch"
        );
        assert_eq!(
            unproven_restored_batch(unproven, false, None, false, None, true, &messages, || {
                false
            }),
            None,
            "no session record"
        );
        for (restore, activated, unactivated, held, existing, no_open_wait, case) in [
            (None, false, None, false, None, true, "not this run"),
            (Some(true), false, None, false, None, true, "proven"),
            (unproven, true, None, false, None, true, "activated"),
            (unproven, false, Some(&named), false, None, true, "summary"),
            (unproven, false, None, true, None, true, "held"),
            (
                unproven,
                false,
                None,
                false,
                Some(same.as_slice()),
                true,
                "marked",
            ),
            (unproven, false, None, false, None, false, "open wait"),
        ] {
            assert_eq!(
                unproven_restored_batch(
                    restore,
                    activated,
                    unactivated,
                    held,
                    existing,
                    no_open_wait,
                    &messages,
                    unprobed
                ),
                None,
                "{case}"
            );
        }
        let mut answered = messages;
        answered.push(providers::Message {
            role: providers::Role::Assistant,
            content: vec![providers::ContentBlock::Text {
                text: "done".into(),
            }],
        });
        assert_eq!(
            unproven_restored_batch(
                unproven, false, None, false, None, true, &answered, unprobed
            ),
            None,
            "the last step is no batch"
        );
    }

    // Given: a probe of the run's SDK session record
    // When: it finds one, finds none, or fails
    // Then: a failure counts as holding one
    #[test]
    fn a_failed_session_probe_counts_as_a_held_record() {
        let run = RunId::new(1);
        assert!(session_probe_holds(run, Ok::<_, &str>(true)));
        assert!(!session_probe_holds(run, Ok::<_, &str>(false)));
        assert!(session_probe_holds(run, Err("io")));
    }

    fn batch_messages(calls: &[&str], results: &[&str]) -> Vec<providers::Message> {
        use providers::{ContentBlock, Message, Role, ToolResultContent};
        vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "goal".into(),
                }],
            },
            Message {
                role: Role::Assistant,
                content: calls
                    .iter()
                    .map(|id| ContentBlock::ToolUse {
                        id: (*id).into(),
                        name: "read".into(),
                        input: serde_json::json!({"path": id}),
                    })
                    .collect(),
            },
            Message {
                role: Role::User,
                content: results
                    .iter()
                    .map(|id| ContentBlock::ToolResult {
                        tool_call_id: (*id).into(),
                        content: vec![ToolResultContent::Text { text: "ok".into() }],
                        is_error: false,
                    })
                    .collect(),
            },
        ]
    }

    // Given: a history whose last assistant step called tools and has a result for every call
    // When: the batch of a run restarted from each safe point name is read
    // Then: only the two names that leave a finished batch name it, with the calls in the
    // step's own order; no other name does, and nothing is read from the name alone
    #[test]
    fn a_completed_batch_is_named_only_for_the_two_safe_points_that_leave_one() {
        use crate::checkpoint::CheckpointBoundary as Stop;
        use providers::sdk_boundary::StopPoint;
        let messages = batch_messages(&["b", "a"], &["a", "b"]);
        for (name, stop) in [
            (Stop::ToolsApplied, StopPoint::ToolsApplied),
            (Stop::BeforeModelRequest, StopPoint::BeforeModelRequest),
        ] {
            assert_eq!(
                completed_batch(name, &messages, true),
                Some(BoundaryFact::CompletedBatch {
                    calls: vec!["b".into(), "a".into()],
                    stopped_at: stop,
                }),
                "{name:?}"
            );
        }
        for name in [
            Stop::ToolsWaiting,
            Stop::TurnEnd,
            Stop::Terminal,
            Stop::Idle,
        ] {
            assert_eq!(completed_batch(name, &messages, true), None, "{name:?}");
        }
        assert_eq!(
            completed_batch(Stop::ToolsApplied, &messages, false),
            None,
            "a wait that is still open is not a finished batch"
        );
    }

    // Given: a safe point name that fits, and a history that is not a finished batch
    // When: the batch is read
    // Then: none is named: a missing result, a result for another call, a last step that called
    // nothing, and no step at all
    #[test]
    fn the_safe_point_name_alone_names_no_batch() {
        use crate::checkpoint::CheckpointBoundary::ToolsApplied;
        let named = |messages: &[providers::Message]| completed_batch(ToolsApplied, messages, true);
        assert!(named(&batch_messages(&["a", "b"], &["a", "b"])).is_some());
        assert_eq!(
            named(&batch_messages(&["a", "b"], &["a"])),
            None,
            "a result is missing"
        );
        assert_eq!(
            named(&batch_messages(&["a", "b"], &["a", "c"])),
            None,
            "b has no result"
        );
        assert_eq!(named(&batch_messages(&["a", "b"], &[])), None, "no result");
        assert_eq!(
            named(&batch_messages(&[], &[])),
            None,
            "the step called nothing"
        );
        assert_eq!(named(&batch_messages(&["a"], &["a"])[..1]), None, "no step");
    }

    // Given: a restart, a finished batch and a compaction or a seal beside them
    // When: the restart of a finished batch is asked for
    // Then: it is exactly the restart and the batch; the facts of another case are not it
    #[test]
    fn only_a_restart_and_its_batch_alone_are_the_restart_of_a_finished_batch() {
        use providers::sdk_boundary::StopPoint;
        let batch = BoundaryFact::CompletedBatch {
            calls: vec!["a".into()],
            stopped_at: StopPoint::ToolsApplied,
        };
        let mut pending = PendingBoundary::default();
        pending.declare(batch.clone());
        assert_eq!(pending.completed_restart(), None, "no restart");
        pending.declare(cold());
        assert_eq!(
            pending.completed_restart(),
            Some(vec![cold(), batch.clone()])
        );
        assert_eq!(pending.lone_restart(), None, "the restart is not alone");
        pending.declare(BoundaryFact::Seal {
            calls: vec!["w".into()],
        });
        assert_eq!(pending.completed_restart(), None, "a seal beside it");
        assert!(matches!(
            providers::sdk_boundary::SdkBoundary::new("b", "r", pending.facts()),
            Err(providers::sdk_boundary::BoundaryError::Conflict(..))
        ));
        let mut pending = PendingBoundary::default();
        pending.declare(cold());
        pending.declare(batch);
        pending.declare(BoundaryFact::Compaction {
            checkpoint: "cp".into(),
        });
        assert_eq!(pending.completed_restart(), None, "a compaction beside it");
    }

    fn restored() -> BoundaryFact {
        BoundaryFact::Restored(providers::sdk_boundary::RestoredFact {
            restart: RestartFact::default(),
            evidence: "token".into(),
        })
    }

    // Given: a restored run's catalog evidence, and each other kind of fact
    // When: the other fact is declared after it, or the evidence after the other fact
    // Then: they never stand together, and no restart accessor returns the evidence
    #[test]
    fn restored_evidence_stands_alone() {
        use providers::sdk_boundary::StopPoint;
        let others = [
            cold(),
            BoundaryFact::Seal {
                calls: vec!["w".into()],
            },
            BoundaryFact::CompletedBatch {
                calls: vec!["a".into()],
                stopped_at: StopPoint::ToolsApplied,
            },
            BoundaryFact::Member { to: "m".into() },
            BoundaryFact::Compaction {
                checkpoint: "cp".into(),
            },
        ];
        for other in others {
            let mut pending = PendingBoundary::default();
            pending.declare(restored());
            assert_eq!(pending.kinds(), [BoundaryFactKind::Restored]);
            assert_eq!(pending.lone_restart(), None);
            assert_eq!(pending.sealed_restart(), None);
            assert_eq!(pending.completed_restart(), None);
            assert!(!pending.has_restart());
            pending.declare(other.clone());
            assert_eq!(pending.kinds().len(), 1, "{other:?} replaced it");
            assert!(!pending.kinds().contains(&BoundaryFactKind::Restored));

            let mut pending = PendingBoundary::default();
            pending.declare(other.clone());
            pending.declare(restored());
            assert!(
                !pending.kinds().contains(&BoundaryFactKind::Restored),
                "{other:?} was declared first"
            );
        }
    }

    // Given: restored evidence declared twice, and an empty member fact after it
    // When: a request's attempt is built for it and settles
    // Then: it was one fact until then (an empty member names nothing), and it is gone with the
    // attempt
    #[test]
    fn restored_evidence_lasts_one_attempt() {
        let mut pending = PendingBoundary::default();
        pending.declare(restored());
        pending.declare(restored());
        pending.declare(BoundaryFact::Member { to: String::new() });
        assert_eq!(pending.kinds(), [BoundaryFactKind::Restored]);
        pending.settle();
        assert_eq!(pending.kinds(), [BoundaryFactKind::Restored]);
        let handle = pending.handle("run-1").unwrap();
        assert_eq!(handle.facts().len(), 1);
        handle.offer("run-1", "m", true).unwrap();
        pending.settle();
        assert!(pending.kinds().is_empty());
        assert!(pending.handle("run-1").is_none());
    }
}
