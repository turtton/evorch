//! Destroying environments that were unused for 7 days (ADR 0056).
//!
//! The days count from the later of the saved use and the last use of the book, and a margin
//! of an hour and 10 minutes is added, however the process ended before. Only an environment
//! the lane is known to own, with a readable record, no hold and nothing going on is
//! destroyed. One that is awake has its gate read first; one that is asleep is not woken.
//!
//! The destroy is recorded before it is sent, once per environment, and the record ends the
//! ownership. It is sent only when no hold came and the actor was not stopped while it was
//! recorded, and never sent again by itself. A record the storage failed is tried again by a
//! reconcile.
//!
//! Changes of the wall clock are accepted as they are: nothing detects or corrects them.

use std::time::Duration;

use storage::StorageError;
use storage::cloud_ledger::{DestroyOrigin, DestroyRefusal};

use super::destroy::DESTROYED;
use super::idle::{PassView, Power, Tracked};
use super::uses::Saved;
use super::{Actor, HaltCause};
use crate::control::actor::testing::Noted;
use crate::control::lease::{Key, KeyState, ProbeKind};
use crate::control::ownership::Ownership;
use crate::control::{Condition, Withheld};

/// How long after its saved use an environment is destroyed.
const UNUSED_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60 + 60 * 60 + 10 * 60);
/// How long a destroy that did not come about waits before it is looked at again.
const DESTROY_AGAIN_AFTER: Duration = Duration::from_secs(120);

impl Actor {
    /// When the environment was unused for [`UNUSED_FOR`].
    fn expires_at(&self, tracked: &Tracked, state: &KeyState) -> Option<Duration> {
        let Saved::Row { at_ns, .. } = tracked.persist.saved else {
            return None;
        };
        let used = state
            .last_real_use
            .map_or(at_ns, |used| at_ns.max(self.leases.eff(used)));
        let unused = i128::try_from(UNUSED_FOR.as_nanos()).unwrap_or(i128::MAX);
        self.leases.instant_of(i128::from(used) + unused)
    }

    /// When the destroy of the environment is due, `None` when something but the time keeps
    /// it. `reconciling` lets a destroy whose record failed be tried again.
    pub(super) fn destroy_due(
        &self,
        view: &PassView,
        key: &Key,
        tracked: &Tracked,
        reconciling: bool,
    ) -> Option<Duration> {
        let state = view.book.get(key)?;
        let entry = self.owned.incarnations.get(key)?;
        let kept = !view.open
            || tracked.off.is_some()
            || tracked.probing
            || tracked.power == Power::Unknown
            || view.busy.contains(&tracked.env)
            || view.queued.contains(&tracked.env)
            || state.live > 0
            || state.gate.hold.is_some()
            || tracked.persist.pending.is_some()
            || (tracked.destroy_retry && !reconciling)
            || entry.created != Ownership::Owned
            || self.destroys_halted(&key.0)
            || self.sessions_closed(&tracked.env, key.1);
        if kept {
            return None;
        }
        self.expires_at(tracked, state)
            .zip(tracked.destroy_not_before)
            .map(|(at, not_before)| at.max(not_before))
    }

    /// A destroy that was looked at did not come about: neither it nor a sleep is tried again
    /// at once.
    pub(super) fn hold_back_destroy(&mut self, key: &Key) {
        self.defer(key);
        let again = self
            .leases
            .clock()
            .instant()
            .checked_add(DESTROY_AGAIN_AFTER);
        if let Some(tracked) = self.idle.get_mut(key) {
            tracked.destroy_not_before = tracked
                .destroy_not_before
                .zip(again)
                .map(|(held, again)| held.max(again));
        }
    }

    /// Checks that the destroy is still due, records it and sends it. Nothing else is handled
    /// while it is recorded, so only a note may come meanwhile.
    pub(super) async fn idle_destroy(&mut self, key: &Key, reconciling: bool) {
        let view = self.view();
        let env = self.idle.get(key).and_then(|tracked| {
            let due = self.destroy_due(&view, key, tracked, reconciling)?;
            (due <= view.now).then(|| tracked.env.clone())
        });
        let Some(env) = env else {
            return self.hold_back_destroy(key);
        };
        let fence = self.leases.fence(key);
        match self.record_host_destroy(key, DestroyOrigin::Idle).await {
            Ok(Ok(record)) => {
                #[cfg(test)]
                self.sync.host_destroy_record().await;
                let held = self.leases.fence(key) != fence
                    || self
                        .leases
                        .state_of(key)
                        .is_some_and(|state| state.gate.hold.is_some());
                let stopped = self.may_send().is_err();
                // The record ends the ownership, whether or not anything is sent.
                self.retire(&key.0, key.1, DESTROYED);
                self.reevaluate();
                let cause = if held {
                    Some(Withheld::Hold)
                } else {
                    stopped.then_some(Withheld::Stopped)
                };
                match cause {
                    Some(cause) => self.conditions.push(Condition::IdleDestroyWithheld {
                        thread: key.0.clone(),
                        incarnation: key.1,
                        env,
                        op_id: record.op_id,
                        cause,
                    }),
                    None => self.send_destroy(record.op_id, env, None),
                }
            }
            // Recorded before, so it may have been sent.
            Ok(Err(DestroyRefusal::AlreadyRecorded(_))) => {
                self.retire(&key.0, key.1, DESTROYED);
                self.reevaluate();
            }
            Ok(Err(DestroyRefusal::StaleEpoch)) => self.halt(HaltCause::StaleEpoch).await,
            Err(StorageError::WriterClosed) => self.halt(HaltCause::StorageClosed).await,
            // Nothing changed: the lane keeps its environment and may use it.
            Err(_) => {
                if let Some(tracked) = self.idle.get_mut(key) {
                    tracked.destroy_retry = true;
                }
            }
            Ok(Err(_)) => self.quarantine(key.0.clone(), key.1, env),
        }
        self.noted(Noted::IdleDestroy);
    }

    /// Tries again the destroys whose record failed and that are still due.
    pub(super) async fn retry_idle_destroys(&mut self) {
        let keys: Vec<Key> = self
            .idle
            .iter()
            .filter(|(_, tracked)| tracked.destroy_retry)
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if self.may_send().is_err() {
                return;
            }
            let view = self.view();
            let Some(tracked) = self.idle.get(&key) else {
                continue;
            };
            let due = self.destroy_due(&view, &key, tracked, true);
            if due.is_none_or(|due| due > view.now) {
                continue;
            }
            match tracked.power {
                Power::Asleep(_) => self.idle_destroy(&key, true).await,
                Power::Awake(_) => self.start_probe(&key, ProbeKind::Destroy, &view, true),
                Power::Unknown => {}
            }
        }
    }

    /// A use that put the destroy off also ends the wait for its record to be tried again.
    pub(super) fn forget_retry_if_used(&mut self, key: &Key) {
        let Some(state) = self.leases.state_of(key) else {
            return;
        };
        let now = self.leases.clock().instant();
        let put_off = self.idle.get(key).is_some_and(|tracked| {
            tracked.destroy_retry && self.expires_at(tracked, &state).is_none_or(|at| at > now)
        });
        if put_off && let Some(tracked) = self.idle.get_mut(key) {
            tracked.destroy_retry = false;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use tokio::sync::watch;

    use super::*;
    use crate::cap::ThreadKey;
    use crate::control::tests::support::{Fixture, thread};

    /// An actor that applied its first list and looked at no deadline yet, with one asleep
    /// environment whose destroy is due and that nothing keeps.
    async fn due() -> (Fixture, Actor, Key) {
        let fixture = Fixture::new();
        fixture.own_asleep(1).await;
        fixture.expired(1);
        let (_stop, stopping) = watch::channel(false);
        let mut actor = Actor::new(fixture.deps(fixture.provider.clone(), 1), stopping);
        actor.restore().await;
        let listed = actor.tasks.join_next_with_id().await;
        actor.joined(listed.expect("the first list")).await;
        (fixture, actor, (ThreadKey(thread(1)), 1))
    }

    fn due_in(actor: &Actor, view: &PassView, key: &Key) -> Option<Duration> {
        actor.destroy_due(view, key, &actor.idle[key], false)
    }

    // T33
    // Given: an environment whose destroy is due
    // When: nothing changes but that it is leased
    // Then: no destroy is due
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lease_alone_keeps_an_expired_environment() {
        let (_fixture, actor, key) = due().await;
        let mut view = actor.view();
        assert!(due_in(&actor, &view, &key).is_some_and(|at| at <= view.now));

        view.book.get_mut(&key).expect("a tracked key").live = 1;

        assert_eq!(due_in(&actor, &view, &key), None);
    }

    // T33
    // Given: an environment whose destroy is due
    // When: nothing changes but that a call or a write of it goes on
    // Then: no destroy is due
    #[tokio::test(flavor = "multi_thread")]
    async fn a_busy_environment_is_not_destroyed_however_long_unused() {
        let (_fixture, actor, key) = due().await;
        let mut view = actor.view();
        assert!(due_in(&actor, &view, &key).is_some_and(|at| at <= view.now));

        view.busy.insert(actor.idle[&key].env.clone());

        assert_eq!(due_in(&actor, &view, &key), None);
    }
}
