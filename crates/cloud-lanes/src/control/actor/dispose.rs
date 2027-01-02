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
            EnvClass::Foreign => Err(ControlRefusal::NotDisposable),
            // No lane has a name that only a row holds, so it is destroyed as an orphan's is.
            EnvClass::Orphan { .. } | EnvClass::Disposed | EnvClass::RowOnly => {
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
        self.withdraw_incarnation(&thread, incarnation, ControlRefusal::SessionsClosed);
        self.reevaluate();
        if let Some(cause) = halted {
            self.halt(cause).await;
        }
        Err(refusal)
    }

    /// Reads the ledger again: a person may dispose of an incarnation of a lane unless a row
    /// forbids every call. The last one is also kept from them when nothing shows that the
    /// lane had it or something else is to destroy it.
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
        let latest = self.latest(thread).map(|(latest, _)| latest);
        match self.owned.incarnations.get(&(thread.clone(), incarnation)) {
            Some(entry) if latest == Some(incarnation) => {
                self.disposable(thread, incarnation, entry)
            }
            Some(entry) => self.older_disposable(thread, incarnation, entry.state),
            None => Err(ControlRefusal::Quarantined),
        }
    }

    /// An incarnation before the last one: nothing starts it and the actor destroys none by
    /// itself, so only a row that forbids every call keeps a person from it. Whether a
    /// create of it took effect does not matter: its environment was listed.
    fn older_disposable(
        &self,
        thread: &ThreadKey,
        incarnation: u32,
        state: Ownership,
    ) -> Result<(), ControlRefusal> {
        match state {
            Ownership::Ended(_) | Ownership::Closed | Ownership::Superseded => Ok(()),
            Ownership::Quarantined
                if self.halted_thread(thread) && !self.write_refused(thread, incarnation) =>
            {
                Ok(())
            }
            Ownership::OtherProvider => Err(ControlRefusal::OtherProvider),
            // `Superseded` ranks before the last three, so only a quarantine is expected.
            Ownership::Quarantined
            | Ownership::Owned
            | Ownership::Unproven
            | Ownership::Unestablished => Err(ControlRefusal::Quarantined),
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

/// What no request of a [`CloudControl`](super::CloudControl) can bring about, driven on an
/// actor that is not spawned.
#[cfg(test)]
mod tests {
    use cloud::CloudProvider as _;
    use storage::cloud_ledger::{StartKindTag, StartOutcomeTag};
    use tokio::sync::oneshot::{self, error::TryRecvError};
    use tokio::sync::watch;

    use super::super::{Actor, ControlRefusal, Gate, StartReply};
    use crate::cap::{Decision, ThreadKey};
    use crate::control::ownership::Ownership;
    use crate::control::tests::support::*;
    use crate::control::{AutoDestroyScope, Condition};

    /// Lane 1 with two incarnations it created: `env-1` and, planted after it, `env-12`,
    /// which is asleep.
    async fn two_incarnations() -> Fixture {
        let fixture = Fixture::new();
        fixture.own(1).await;
        fixture.plant(
            "cloud_incarnations",
            "INSERT INTO cloud_incarnations VALUES ('thread-1',2,'local','env-12',1,1)",
        );
        fixture.start_at(1, 2, StartKindTag::Create, Some(StartOutcomeTag::Effect));
        fixture.create_environment(12).await;
        fixture.local.sleep(&id(12)).await.unwrap();
        fixture
    }

    /// An actor that has applied its first list. The sender keeps it from counting as
    /// stopped.
    async fn listed(fixture: &Fixture) -> (Actor, watch::Sender<bool>) {
        let (stop, stopped) = watch::channel(false);
        let mut actor = Actor::new(fixture.deps(fixture.provider.clone(), 1), stopped);
        actor.restore().await;
        let list = actor.tasks.join_next_with_id().await.unwrap();
        actor.joined(list).await;
        actor.advance().await;
        assert_eq!(actor.gate, Gate::Open);
        (actor, stop)
    }

    // T-D2 (iii), K-11
    // Given: a wake of the last incarnation whose slot is granted and not yet delivered
    // When: what waits for the first incarnation is withdrawn, as ended and as closed
    // Then: the grant, its slot and the request are as before
    #[tokio::test(flavor = "multi_thread")]
    async fn a_grant_of_the_last_incarnation_outlives_an_earlier_one() {
        let fixture = two_incarnations().await;
        let (mut actor, _stop) = listed(&fixture).await;
        let lane = ThreadKey(thread(1));
        fixture.limits.set_user(0);
        let (reply, mut answer) = oneshot::channel();
        actor.begin(thread(1), StartReply::Wake(reply)).await;
        let ticket = *actor.waiting.keys().next().unwrap();
        fixture.limits.set_user(u32::MAX);
        actor.reevaluate();
        let granted = actor.outbox.clone();
        assert!(matches!(
            granted.iter().collect::<Vec<_>>()[..],
            [Decision::Granted { ticket: of, .. }] if *of == ticket
        ));
        let reserved = actor.book.snapshot().reservations;
        assert_eq!(reserved.len(), 1);

        for refusal in [ControlRefusal::Ended, ControlRefusal::SessionsClosed] {
            actor.withdraw_incarnation(&lane, 1, refusal);
            assert_eq!(actor.outbox, granted, "{refusal:?}");
            assert_eq!(actor.book.snapshot().reservations, reserved);
            assert!(actor.waiting.contains_key(&ticket));
            assert_eq!(answer.try_recv(), Err(TryRecvError::Empty));
        }

        // The grant is there to be taken back: its own incarnation does.
        actor.withdraw_incarnation(&lane, 2, ControlRefusal::Ended);
        assert!(actor.outbox.is_empty());
        assert!(actor.book.snapshot().reservations.is_empty());
        assert!(actor.waiting.is_empty());
        assert_eq!(answer.try_recv(), Ok(Err(ControlRefusal::Ended)));
    }

    // T-D1
    // Given: a lane with two incarnations, and one whose first is of another provider
    // When: an incarnation the lane does not have, another provider's, and a quarantined one
    // of a halted thread before and after a refused write are checked
    // Then: only the quarantined one with no refused write may be disposed of
    #[tokio::test(flavor = "multi_thread")]
    async fn what_no_observation_offers_is_checked_too() {
        let fixture = two_incarnations().await;
        fixture.bind(2, storage::cloud_ledger::ProviderTag::Local);
        fixture.plant(
            "cloud_incarnations",
            "INSERT INTO cloud_incarnations VALUES ('thread-2',1,'fly','env-2',1,1), \
             ('thread-2',2,'local','env-22',1,1)",
        );
        let (mut actor, _stop) = listed(&fixture).await;
        let lane = ThreadKey(thread(1));
        let quarantined = Err(ControlRefusal::Quarantined);

        for number in [0, 3] {
            assert_eq!(actor.check_disposable(&lane, number).await, quarantined);
        }
        assert_eq!(
            actor.check_disposable(&ThreadKey(thread(2)), 1).await,
            Err(ControlRefusal::OtherProvider)
        );

        let first = (lane.clone(), 1);
        actor.owned.incarnations.get_mut(&first).unwrap().state = Ownership::Quarantined;
        assert_eq!(actor.check_disposable(&lane, 1).await, quarantined);
        let halted = AutoDestroyScope::Thread(lane.clone());
        actor
            .owned
            .conditions
            .push(Condition::AutoDestroyHalted(halted));
        assert_eq!(actor.check_disposable(&lane, 1).await, Ok(()));
        actor.conditions.push(Condition::WriteRefused {
            thread: lane.clone(),
            incarnation: 1,
            env: env(1),
        });
        assert_eq!(actor.check_disposable(&lane, 1).await, quarantined);
    }
}
