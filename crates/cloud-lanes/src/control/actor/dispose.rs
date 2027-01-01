//! Dispose: a person destroys an environment picked from a list.
//!
//! Every applied list is kept as one observation, and a dispose names the observation, the
//! environment and what the person saw it as. Only the last observation is accepted, and only
//! while nothing goes on with the environment and nothing changed it since.
//!
//! An open lane keeps its lane and loses the environment. Its sessions are closed before the
//! destroy is recorded and cannot be opened again, so when the record fails nothing is
//! started on the environment by this process, although the lane still has it.

use std::collections::{BTreeMap, BTreeSet};

use cloud::EnvState;
use storage::StorageError;
use storage::cloud_ledger::{
    CloudBindingRead, DestroyOrigin, DestroyOutcomeTag, DestroyRead, DestroyRefusal, DestroyTarget,
    NewCloudDestroy,
};

use super::destroy::DESTROYED;
use super::{
    Actor, Classes, CloseSeen, ControlRefusal, HaltCause, Reply, blocking, class_of, provider_tag,
};
use crate::cap::{EnvKey, ThreadKey};
use crate::control::ownership::{LaneEnvironment, Ownership};
use crate::control::{AutoDestroyScope, Condition, EnvClass};
use crate::ledger::{HumanWaiver, env_key};

/// One applied list of one actor. No other actor, not even one that restores the same
/// database again, gives the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservationId {
    nonce: u128,
    seq: u64,
}

impl ObservationId {
    #[cfg(test)]
    pub(crate) fn parts(self) -> (u128, u64) {
        (self.nonce, self.seq)
    }
}

/// The environments of this provider that the last applied list shows. One that something
/// was going on with, or that changed while the list was taken, is left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub id: ObservationId,
    pub environments: BTreeMap<EnvKey, Observed>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub class: EnvClass,
    pub state: EnvState,
}

/// What a person asks to destroy, as they saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disposal {
    pub observation: ObservationId,
    pub env: EnvKey,
    pub class: EnvClass,
}

/// A destroy that was recorded and sent, and what it did, as
/// [`destroy_result`](crate::control::classify::destroy_result) reads the answer:
/// [`DestroyOutcomeTag::Unknown`] also when the actor stopped or halted before the provider
/// answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisposeOutcome {
    pub op_id: u64,
    pub result: DestroyOutcomeTag,
}

/// The environments that the readable destroys of orphans name.
pub(super) fn disposed(destroys: &[DestroyRead]) -> BTreeSet<EnvKey> {
    destroys
        .iter()
        .filter_map(|read| match read {
            DestroyRead::Readable(record)
                if matches!(record.target, DestroyTarget::Orphan { .. }) =>
            {
                env_key(record.provider, &record.env_name)
            }
            DestroyRead::Readable(_) | DestroyRead::Unreadable { .. } => None,
        })
        .collect()
}

impl Actor {
    /// Keeps what a list that was applied shows, in place of the one before.
    pub(super) fn observe(&mut self, seq: u64, listed: Vec<(EnvKey, EnvState)>) {
        let lanes: BTreeMap<&EnvKey, (&ThreadKey, u32)> = self
            .owned
            .incarnations
            .iter()
            .map(|((thread, incarnation), entry)| (&entry.env, (thread, *incarnation)))
            .collect();
        let classes = Classes {
            lanes: &lanes,
            disposed: &self.disposed,
            names: &self.names,
            ambiguous: self.ambiguous,
        };
        let environments = listed
            .into_iter()
            .map(|(env, state)| {
                let class = class_of(&classes, &env, self.name_source.is_ours(&env.name));
                (env, Observed { class, state })
            })
            .collect();
        let id = ObservationId {
            nonce: self.nonce,
            seq,
        };
        self.observation = Some(Observation { id, environments });
    }

    /// Records a person's destroy and sends it.
    pub(super) async fn dispose(
        &mut self,
        by: HumanWaiver,
        disposal: Disposal,
        reply: Reply<DisposeOutcome>,
    ) {
        let env = disposal.env.clone();
        let sendable = match self.record_disposal(&by, disposal).await {
            // A stop may have arrived while the record was committed.
            Ok(op_id) => self.may_send().map(|()| op_id),
            Err(refusal) => Err(refusal),
        };
        match sendable {
            Ok(op_id) => self.send_destroy(op_id, env, Some(reply)),
            Err(refusal) => {
                let _ = reply.send(Err(refusal));
            }
        }
    }

    /// The operation ID of the committed destroy.
    async fn record_disposal(
        &mut self,
        by: &HumanWaiver,
        disposal: Disposal,
    ) -> Result<u64, ControlRefusal> {
        self.open_gate()?;
        let Disposal {
            observation,
            env,
            class,
        } = disposal;
        let shown = self.observation.as_ref().is_some_and(|current| {
            current.id == observation
                && current
                    .environments
                    .get(&env)
                    .is_some_and(|observed| observed.class == class)
        });
        if !shown {
            return Err(ControlRefusal::Stale);
        }
        // Before the change: an operation going on also changed the environment.
        if self.busy().contains(&env) {
            return Err(ControlRefusal::Busy);
        }
        if self
            .changed
            .get(&env)
            .is_some_and(|changed| *changed >= observation.seq)
        {
            return Err(ControlRefusal::Stale);
        }
        match class {
            EnvClass::Foreign | EnvClass::RowOnly => Err(ControlRefusal::NotDisposable),
            EnvClass::Orphan { .. } | EnvClass::Disposed => {
                self.record_orphan_disposal(by, env).await
            }
            EnvClass::Lane {
                thread,
                incarnation,
            } => self.record_lane_disposal(by, thread, incarnation).await,
        }
    }

    async fn record_orphan_disposal(
        &mut self,
        by: &HumanWaiver,
        env: EnvKey,
    ) -> Result<u64, ControlRefusal> {
        let destroy = NewCloudDestroy {
            target: DestroyTarget::Orphan {
                provider: provider_tag(self.kind),
                env_name: env.name.as_str().to_owned(),
            },
            origin: DestroyOrigin::Human(by.provenance()),
            epoch: self.epoch,
            at_ns: self.now_ns(),
        };
        let recorded = blocking(&self.store, move |store| {
            store.record_cloud_destroy(destroy)
        })
        .await;
        match recorded {
            Ok(Ok(record)) => {
                // As a restore would read it: a row names the environment from now on.
                let tag = provider_tag(self.kind).as_str().to_owned();
                self.names.named.insert((tag, env.name.as_str().to_owned()));
                self.disposed.insert(env);
                Ok(record.op_id)
            }
            Ok(Err(DestroyRefusal::StaleEpoch)) => {
                self.halt(HaltCause::StaleEpoch).await;
                Err(ControlRefusal::Halted(HaltCause::StaleEpoch))
            }
            Ok(Err(DestroyRefusal::NameInLedger)) => Err(ControlRefusal::NotDisposable),
            Ok(Err(_)) => Err(ControlRefusal::Storage),
            Err(error) => Err(self.storage_failed(&error).await),
        }
    }

    /// Closes the sessions of the incarnation, records its destroy and only then ends the
    /// ownership. The close of the lane is neither required nor requested.
    async fn record_lane_disposal(
        &mut self,
        by: &HumanWaiver,
        thread: ThreadKey,
        incarnation: u32,
    ) -> Result<u64, ControlRefusal> {
        self.check_disposable(&thread, incarnation).await?;
        self.close_sessions(thread.clone(), incarnation);
        let destroy = NewCloudDestroy {
            target: DestroyTarget::Lane {
                thread_id: thread.0.clone(),
                incarnation,
            },
            origin: DestroyOrigin::Human(by.provenance()),
            epoch: self.epoch,
            at_ns: self.now_ns(),
        };
        let recorded = blocking(&self.store, move |store| {
            store.record_cloud_destroy(destroy)
        })
        .await;
        let (refusal, halted) = match recorded {
            Ok(Ok(record)) => {
                self.retire(&thread, incarnation, DESTROYED);
                self.reevaluate();
                return Ok(record.op_id);
            }
            Ok(Err(DestroyRefusal::StaleEpoch)) => {
                let cause = HaltCause::StaleEpoch;
                (ControlRefusal::Halted(cause), Some(cause))
            }
            Err(StorageError::WriterClosed) => {
                let cause = HaltCause::StorageClosed;
                (ControlRefusal::Halted(cause), Some(cause))
            }
            Ok(Err(DestroyRefusal::NoRestore)) | Err(_) => (ControlRefusal::Storage, None),
            Ok(Err(_)) => (ControlRefusal::Quarantined, None),
        };
        // The lane keeps the environment and no session can reach it: what waits to start it
        // is answered so, before a halt would answer it otherwise.
        self.withdraw(&thread, ControlRefusal::SessionsClosed);
        self.reevaluate();
        if let Some(cause) = halted {
            self.halt(cause).await;
        }
        Err(refusal)
    }

    /// Reads the ledger again: a person may dispose of the last incarnation of a lane unless
    /// nothing shows that the lane had it, something else is to destroy it or a row forbids
    /// every call.
    async fn check_disposable(
        &mut self,
        thread: &ThreadKey,
        incarnation: u32,
    ) -> Result<(), ControlRefusal> {
        let thread_id = thread.0.clone();
        let binding = blocking(&self.store, move |store| store.cloud_binding(thread_id)).await;
        let binding = match binding {
            Ok(binding) => binding,
            Err(error) => return Err(self.storage_failed(&error).await),
        };
        self.may_send()?;
        let binding = match binding {
            None => return Err(ControlRefusal::NotCloud),
            Some(CloudBindingRead::Unreadable { .. }) => return Err(ControlRefusal::Quarantined),
            Some(CloudBindingRead::Bound(binding)) => binding,
        };
        if binding.provider != provider_tag(self.kind) {
            return Err(ControlRefusal::OtherProvider);
        }
        if binding.destroy.is_some() {
            self.retire_closed(vec![thread.clone()]);
        }
        if self.owned.quarantined_threads.contains(thread) {
            return Err(ControlRefusal::Quarantined);
        }
        match self.latest(thread) {
            Some((latest, entry)) if latest == incarnation => {
                self.disposable(thread, incarnation, entry)
            }
            _ => Err(ControlRefusal::Quarantined),
        }
    }

    fn disposable(
        &self,
        thread: &ThreadKey,
        incarnation: u32,
        entry: &LaneEnvironment,
    ) -> Result<(), ControlRefusal> {
        match entry.state {
            Ownership::Owned | Ownership::Unproven | Ownership::Ended(_) => Ok(()),
            Ownership::Unestablished => Err(ControlRefusal::NotOpened),
            Ownership::Closed => match entry.created {
                Ownership::Unestablished => Err(ControlRefusal::NotOpened),
                // The destroy of a close seen while running is the actor's own.
                Ownership::Owned
                    if self.closes.get(thread) == Some(&CloseSeen::Live)
                        && !self.destroys_halted(thread) =>
                {
                    Err(ControlRefusal::Busy)
                }
                _ => Ok(()),
            },
            // What stops only the automatic destroys of the thread does not stop a person.
            Ownership::Quarantined
                if self.halted_thread(thread) && !self.write_refused(thread, incarnation) =>
            {
                Ok(())
            }
            Ownership::Quarantined | Ownership::Superseded => Err(ControlRefusal::Quarantined),
            Ownership::OtherProvider => Err(ControlRefusal::OtherProvider),
        }
    }

    /// Whether a destroy row of this thread whose name cannot be read halts its automatic
    /// destroys.
    fn halted_thread(&self, thread: &ThreadKey) -> bool {
        self.owned.conditions.iter().any(|condition| {
            matches!(
                condition,
                Condition::AutoDestroyHalted(AutoDestroyScope::Thread(halted)) if halted == thread
            )
        })
    }

    fn write_refused(&self, thread: &ThreadKey, incarnation: u32) -> bool {
        self.conditions.iter().any(|condition| {
            matches!(
                condition,
                Condition::WriteRefused { thread: refused, incarnation: of, .. }
                    if refused == thread && *of == incarnation
            )
        })
    }

    pub(super) fn reevaluate(&mut self) {
        let decisions = self.book.reevaluate(&*self.limits);
        self.outbox.extend(decisions);
    }

    /// The environments their lanes still have and no session of this process can reach.
    pub(super) fn closed_session_conditions(&self) -> impl Iterator<Item = Condition> + '_ {
        self.owned
            .incarnations
            .iter()
            .filter(|((thread, incarnation), entry)| {
                entry.env.provider == self.kind
                    && matches!(
                        entry.state,
                        Ownership::Owned | Ownership::Unproven | Ownership::Unestablished
                    )
                    && self
                        .latest(thread)
                        .is_some_and(|(latest, _)| latest == *incarnation)
                    && self.sessions_closed(&entry.env, *incarnation)
            })
            .map(|((thread, incarnation), entry)| Condition::SessionsClosed {
                thread: thread.clone(),
                incarnation: *incarnation,
                env: entry.env.clone(),
            })
    }
}
