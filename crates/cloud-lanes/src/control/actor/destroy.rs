//! Destroy: the environments of closed lanes, and the flight of every destroy call.
//!
//! The last environment of a lane whose close is first seen while the actor runs is destroyed,
//! once a create is known to have made it and nothing else goes on with it. A close that was
//! there at the restore is only shown: a destroy may have been sent for it and lost with its
//! record. A destroy is recorded before it is sent, and never sent again by itself.

use std::sync::Arc;

use cloud::EnvironmentId;
use storage::StorageError;
use storage::cloud_ledger::{
    DestroyOrigin, DestroyOutcomeTag, DestroyRecord, DestroyRefusal, DestroyTarget, NewCloudDestroy,
};

use super::{Actor, Answer, DisposeOutcome, HaltCause, Reply, blocking, not_running};
use crate::cap::{EnvKey, ThreadKey};
use crate::control::ownership::{EndedBy, Ownership};
use crate::control::{AutoDestroyScope, Condition, Unrecorded};

#[cfg(test)]
tokio::task_local! {
    /// The operation ID of the destroy record a provider call is made under.
    pub(crate) static DESTROY_OP: u64;
}

pub(super) const DESTROYED: Ownership = Ownership::Ended(EndedBy::DestroyRecorded);

/// When the actor learnt of the close of a lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseSeen {
    AtRestore,
    Live,
}

/// A destroy of a closed lane that is still to be recorded.
pub(super) struct AutoDestroy {
    /// The storage failed the record; only a reconcile tries again.
    retry: bool,
}

/// A destroy in flight.
pub(super) struct DestroyFlight {
    op_id: u64,
    pub(super) env: EnvKey,
    /// The person who asked for it, if one did.
    reply: Option<Reply<DisposeOutcome>>,
}

impl DestroyFlight {
    /// Answers a call whose result will not be used.
    pub(super) fn abandon(self) {
        if let Some(reply) = self.reply {
            let _ = reply.send(Ok(DisposeOutcome {
                op_id: self.op_id,
                result: DestroyOutcomeTag::Unknown,
            }));
        }
    }
}

/// What a destroy did, to be recorded. While the storage fails it, it is held back and its
/// environment stays busy.
pub(super) struct HeldDestroy {
    op_id: u64,
    pub(super) env: EnvKey,
    result: DestroyOutcomeTag,
}

impl Actor {
    /// Notes a close seen while running and, the first time, that the last environment of the
    /// lane is to be destroyed.
    pub(super) fn note_close(&mut self, thread: &ThreadKey) {
        if self.closes.contains_key(thread) {
            return;
        }
        self.closes.insert(thread.clone(), CloseSeen::Live);
        if let Some((incarnation, _)) = self.latest(thread) {
            self.auto
                .insert((thread.clone(), incarnation), AutoDestroy { retry: false });
        }
    }

    /// Records and sends the destroys that are due. Returns whether anything changed, after
    /// which the decisions of the cap are to be delivered and this is to be called again.
    pub(super) async fn destroy_closed(&mut self, reconciling: bool) -> bool {
        if self.auto.is_empty() {
            return false;
        }
        let busy = self.busy();
        let mut changed = false;
        let candidates: Vec<(ThreadKey, u32)> = self.auto.keys().cloned().collect();
        for key in candidates {
            // The record of an earlier one may have halted the actor, or a stop arrived.
            if self.may_send().is_err() {
                break;
            }
            let entry = self.owned.incarnations.get(&key).filter(|entry| {
                entry.env.provider == self.kind
                    && entry.state == Ownership::Closed
                    && !self.owned.quarantined_threads.contains(&key.0)
                    && !self.destroys_halted(&key.0)
            });
            let Some(entry) = entry else {
                self.auto.remove(&key);
                changed = true;
                continue;
            };
            // What is going on may still show what the lane created.
            if busy.contains(&entry.env) {
                continue;
            }
            if entry.created != Ownership::Owned {
                self.auto.remove(&key);
                changed = true;
                continue;
            }
            if !reconciling && self.auto.get(&key).is_some_and(|auto| auto.retry) {
                continue;
            }
            let env = entry.env.clone();
            changed |= self.destroy_lane(key, env).await;
        }
        changed
    }

    /// Records the destroy of a closed lane and sends it. False when the storage failed the
    /// record and nothing changed.
    async fn destroy_lane(&mut self, key: (ThreadKey, u32), env: EnvKey) -> bool {
        match self
            .record_host_destroy(&key, DestroyOrigin::LaneClose)
            .await
        {
            Ok(Ok(record)) => {
                self.auto.remove(&key);
                self.retire(&key.0, key.1, DESTROYED);
                // A stop may have arrived while the record was committed.
                if self.may_send().is_ok() {
                    self.send_destroy(record.op_id, env, None);
                }
            }
            // Recorded before, so it may have been sent.
            Ok(Err(DestroyRefusal::AlreadyRecorded(_))) => {
                self.auto.remove(&key);
                self.retire(&key.0, key.1, DESTROYED);
            }
            Ok(Err(DestroyRefusal::StaleEpoch)) => self.halt(HaltCause::StaleEpoch).await,
            Err(StorageError::WriterClosed) => self.halt(HaltCause::StorageClosed).await,
            Err(_) => {
                if let Some(auto) = self.auto.get_mut(&key) {
                    auto.retry = true;
                }
                return false;
            }
            Ok(Err(_)) => {
                self.auto.remove(&key);
                self.quarantine(key.0, key.1, env);
            }
        }
        true
    }

    /// Records a destroy of the host's own of the environment of a lane.
    pub(super) async fn record_host_destroy(
        &mut self,
        key: &(ThreadKey, u32),
        origin: DestroyOrigin,
    ) -> Result<Result<DestroyRecord, DestroyRefusal>, StorageError> {
        let destroy = NewCloudDestroy {
            target: DestroyTarget::Lane {
                thread_id: key.0.0.clone(),
                incarnation: key.1,
            },
            origin,
            epoch: self.epoch,
            at_ns: self.now_ns(),
        };
        blocking(&self.store, move |store| {
            store.record_cloud_destroy(destroy)
        })
        .await
    }

    /// Sends the call a committed record is about.
    pub(super) fn send_destroy(
        &mut self,
        op_id: u64,
        env: EnvKey,
        reply: Option<Reply<DisposeOutcome>>,
    ) {
        self.changed.insert(env.clone(), self.seq);
        let provider = Arc::clone(&self.provider);
        let id = EnvironmentId::new(env.name.as_str());
        let call = async move { Answer::Destroy(provider.destroy(&id).await) };
        // Around the future of the call: a task local does not follow a spawn.
        #[cfg(test)]
        let call = DESTROY_OP.scope(op_id, call);
        let task = self.tasks.spawn(call);
        self.destroys
            .insert(task.id(), DestroyFlight { op_id, env, reply });
    }

    pub(super) async fn destroyed(&mut self, flight: DestroyFlight, result: DestroyOutcomeTag) {
        let DestroyFlight { op_id, env, reply } = flight;
        self.changed.insert(env.clone(), self.seq);
        self.write_destroy(HeldDestroy { op_id, env, result }).await;
        // What the call did is known, whatever became of its record.
        if let Some(reply) = reply {
            let _ = reply.send(Ok(DisposeOutcome { op_id, result }));
        }
        #[cfg(test)]
        self.destroys_done.send_modify(|done| *done += 1);
    }

    /// Records what a destroy did and only then tells the cap. Only a verified absence frees
    /// the slot here; after every other result a list does.
    pub(super) async fn write_destroy(&mut self, held: HeldDestroy) {
        let (op_id, result, at_ns) = (held.op_id, held.result, self.now_ns());
        let recorded = blocking(&self.store, move |store| {
            store.record_cloud_destroy_outcome(op_id, result, at_ns)
        })
        .await;
        match recorded {
            Ok(recorded) => {
                self.changed.insert(held.env.clone(), self.seq);
                if recorded.is_err() {
                    self.conditions.push(Condition::DestroyOutcomeRefused {
                        op_id,
                        env: held.env,
                    });
                } else if result == DestroyOutcomeTag::Confirmed {
                    self.apply(vec![not_running(&held.env)]);
                }
            }
            Err(StorageError::WriterClosed) => self.halt(HaltCause::StorageClosed).await,
            Err(_) => self.held_destroys.push_back(held),
        }
    }

    pub(super) fn destroys_halted(&self, thread: &ThreadKey) -> bool {
        self.owned
            .conditions
            .iter()
            .any(|condition| match condition {
                Condition::AutoDestroyHalted(AutoDestroyScope::Install) => true,
                Condition::AutoDestroyHalted(AutoDestroyScope::Thread(halted)) => halted == thread,
                _ => false,
            })
    }

    /// The conditions about destroys, as of now.
    pub(super) fn destroy_conditions(&self) -> impl Iterator<Item = Condition> + '_ {
        let pending = self
            .held_destroys
            .iter()
            .map(|held| Condition::DestroyOutcomePending {
                op_id: held.op_id,
                env: held.env.clone(),
            });
        let unrecorded = self
            .closes
            .iter()
            .filter_map(|(thread, seen)| self.unrecorded(thread, *seen));
        pending.chain(unrecorded)
    }

    /// The environment of a closed lane that may be there with no destroy recorded, unless
    /// one is about to be.
    fn unrecorded(&self, thread: &ThreadKey, seen: CloseSeen) -> Option<Condition> {
        let (incarnation, entry) = self.latest(thread)?;
        if entry.env.provider != self.kind
            || entry.state != Ownership::Closed
            || !matches!(entry.created, Ownership::Owned | Ownership::Unproven)
        {
            return None;
        }
        let failed = || {
            let auto = self.auto.get(&(thread.clone(), incarnation));
            auto.is_some_and(|auto| auto.retry)
        };
        let cause = if seen == CloseSeen::AtRestore {
            Unrecorded::ClosedBeforeRestore
        } else if self.destroys_halted(thread) {
            Unrecorded::AutoDestroyHalted
        } else if entry.created == Ownership::Unproven {
            Unrecorded::CreateUnproven
        } else if failed() {
            Unrecorded::RecordFailed
        } else {
            return None;
        };
        Some(Condition::DestroyUnrecorded {
            thread: thread.clone(),
            incarnation,
            env: entry.env.clone(),
            cause,
        })
    }
}
