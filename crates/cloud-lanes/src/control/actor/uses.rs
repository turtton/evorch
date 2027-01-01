//! The use records of the tracked environments: what of the book is saved in the ledger, and
//! when (ADR 0056).
//!
//! The record of an incarnation keeps the latest time it was used and the hold on it, so that
//! the days it was unused are counted across restarts and a hold outlives the process. A
//! restore reads the records; one that cannot be read keeps its environment.
//!
//! A write is due at once for a missing record, for a hold that differs from the stored one
//! and for a create or wake; those that arise within a step are made before the actor waits
//! again. A use that goes on, or ended, is saved no later than 10 minutes after the time the
//! record has. A stop saves once what the records do not have. A failed write is tried again
//! after 60 seconds, and no lease is granted on an old record meanwhile.
//!
//! What a crash loses: of the periodic saves, the uses of up to the last 10 minutes. That
//! bound does not cover an immediate save that had not committed: a process lost between the
//! effect of a create or wake and that commit keeps the time the record had before.

use std::collections::BTreeMap;
use std::time::Duration;

use storage::StorageError;
use storage::cloud_ledger::{
    EnvUse, EnvUseRead, EnvUseRefusal, HoldKind, NewEnvUse, SavedHold, UseBasis,
};

use super::{Actor, ControlRefusal, Gate, HaltCause, blocking};
use crate::cap::ThreadKey;
use crate::control::Condition;
use crate::control::actor::testing::Noted;
use crate::control::gate::{AnomalyKind, CallId, HoldCause};
use crate::control::lease::{HoldRecord, Key, KeyState, LeaseBook};
use crate::ledger::env_key;

/// A record this old or older is saved before a lease, and a use that goes on is saved no
/// later than this after the time the record has.
const FRESH_FOR: Duration = Duration::from_secs(10 * 60);
/// How long after a failed write the next one is made.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// What the ledger holds for the key, as far as the actor knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Saved {
    Row {
        at_ns: i64,
        hold: Option<SavedHold>,
    },
    Missing,
    /// The record cannot be read or names another environment: it is never overwritten and
    /// its environment is never destroyed for being unused.
    Anomaly,
}

/// A write that failed and is to be made again.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pending {
    /// When the first write failed.
    since: Duration,
    /// `None` when it is too far ahead to be represented.
    retry_at: Option<Duration>,
}

/// The state of the record of one tracked key.
#[derive(Debug)]
pub(super) struct Persist {
    pub(super) saved: Saved,
    /// The last real use of the book that the stored time covers.
    saved_use: Option<Duration>,
    /// When a use that the stored time does not cover, or that goes on, is to be saved.
    next_use_save: Option<Duration>,
    pub(super) pending: Option<Pending>,
}

/// What became of one write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Write {
    Saved,
    /// The stored record cannot be read: the key is an anomaly from now on.
    Unreadable,
    Pending,
    /// The ledger no longer shows the incarnation: the key is quarantined.
    Lost,
    Halted(HaltCause),
}

impl Persist {
    pub(super) const fn new() -> Self {
        Self {
            saved: Saved::Missing,
            saved_use: None,
            next_use_save: None,
            pending: None,
        }
    }

    fn unsaved_use(&self, state: &KeyState) -> Option<Duration> {
        state
            .last_real_use
            .filter(|used| Some(*used) > self.saved_use)
    }

    fn hold_differs(&self, leases: &LeaseBook, state: &KeyState) -> bool {
        let held = state
            .gate
            .hold
            .as_ref()
            .map(|record| saved_hold(leases, record));
        match &self.saved {
            Saved::Row { hold, .. } => *hold != held,
            Saved::Missing => held.is_some(),
            Saved::Anomaly => false,
        }
    }

    /// When the next write is due.
    pub(super) fn due_at(
        &self,
        leases: &LeaseBook,
        state: &KeyState,
        now: Duration,
    ) -> Option<Duration> {
        if self.saved == Saved::Anomaly {
            return None;
        }
        if let Some(pending) = self.pending {
            return pending.retry_at;
        }
        if self.saved == Saved::Missing || self.hold_differs(leases, state) {
            return Some(now);
        }
        if state.live > 0 || self.unsaved_use(state).is_some() {
            return self.next_use_save;
        }
        None
    }

    /// The write that is to be made now, and the use its time covers. `leasing` counts the
    /// lease that is about to be granted as a use.
    fn write_of(
        &self,
        ledger: &Ledger<'_>,
        key: &Key,
        state: &KeyState,
        leasing: bool,
    ) -> (NewEnvUse, Option<Duration>) {
        let leases = ledger.leases;
        let now = leases.clock().instant();
        let (at_ns, basis, covers) = if leasing || state.live > 0 {
            (leases.stamp(now), UseBasis::Use, Some(now))
        } else if let Some(used) = self.unsaved_use(state) {
            (leases.stamp(used), UseBasis::Use, Some(used))
        } else if let Saved::Row { at_ns, .. } = &self.saved {
            // The ledger keeps the later time and a basis of use: nothing is moved.
            (*at_ns, UseBasis::Restore, None)
        } else {
            (leases.stamp(ledger.restored), UseBasis::Restore, None)
        };
        let new = NewEnvUse {
            thread_id: key.0.0.clone(),
            incarnation: key.1,
            last_used_at_ns: at_ns,
            basis,
            hold: state
                .gate
                .hold
                .as_ref()
                .map(|record| saved_hold(leases, record)),
            epoch: ledger.epoch,
        };
        (new, covers)
    }

    fn written(&mut self, leases: &LeaseBook, record: EnvUse, covers: Option<Duration>) {
        self.next_use_save = next_use_save(leases, record.last_used_at_ns);
        self.saved_use = self.saved_use.max(covers);
        self.saved = Saved::Row {
            at_ns: record.last_used_at_ns,
            hold: record.hold,
        };
        self.pending = None;
    }

    fn failed(&mut self, now: Duration) {
        let since = self.pending.map_or(now, |pending| pending.since);
        self.pending = Some(Pending {
            since,
            retry_at: now.checked_add(RETRY_AFTER),
        });
    }
}

/// What a write is made from besides the book of its key.
struct Ledger<'a> {
    leases: &'a LeaseBook,
    epoch: storage::cloud_ledger::Epoch,
    restored: Duration,
}

/// Within [`FRESH_FOR`] of the time the record has.
fn next_use_save(leases: &LeaseBook, at_ns: i64) -> Option<Duration> {
    let now = leases.clock().instant();
    let fresh = u64::try_from(FRESH_FOR.as_nanos()).unwrap_or(u64::MAX);
    let age = leases.stamp(now).saturating_sub(at_ns);
    let age = u64::try_from(age).unwrap_or_default().min(fresh);
    now.checked_add(Duration::from_nanos(fresh - age))
}

fn fresh(leases: &LeaseBook, at_ns: i64) -> bool {
    let age = leases.stamp(leases.clock().instant()).saturating_sub(at_ns);
    u128::try_from(age).map_or(true, |age| age < FRESH_FOR.as_nanos())
}

fn saved_hold(leases: &LeaseBook, record: &HoldRecord) -> SavedHold {
    let (kind, holder) = match &record.cause {
        HoldCause::Unfinished(call_id) => (HoldKind::Unfinished, Some(call_id)),
        HoldCause::Anomaly { kind, holder } => {
            let kind = match kind {
                AnomalyKind::Unsettled => HoldKind::Unsettled,
                AnomalyKind::Unstated => HoldKind::Unstated,
                AnomalyKind::GateUnreadable => HoldKind::GateUnreadable,
                AnomalyKind::GateMissing => HoldKind::GateMissing,
                AnomalyKind::Contradictory => HoldKind::Contradictory,
            };
            (kind, holder.as_ref())
        }
    };
    let carried = i64::try_from(record.carried.as_nanos()).unwrap_or(i64::MAX);
    SavedHold {
        kind,
        call_id: holder.map(|call_id| call_id.0.clone()),
        since_ns: leases.eff(record.since).saturating_sub(carried),
    }
}

fn hold_cause(hold: &SavedHold) -> HoldCause {
    let holder = hold.call_id.clone().map(CallId);
    let kind = match (hold.kind, &holder) {
        (HoldKind::Unfinished, Some(call_id)) => return HoldCause::Unfinished(call_id.clone()),
        (HoldKind::Unfinished | HoldKind::Contradictory, _) => AnomalyKind::Contradictory,
        (HoldKind::Unsettled, _) => AnomalyKind::Unsettled,
        (HoldKind::Unstated, _) => AnomalyKind::Unstated,
        (HoldKind::GateUnreadable, _) => AnomalyKind::GateUnreadable,
        (HoldKind::GateMissing, _) => AnomalyKind::GateMissing,
    };
    HoldCause::Anomaly { kind, holder }
}

impl Actor {
    /// The record of each key that has one: `None` when it cannot be used. A record that
    /// cannot be read is also shown, and one that names no key stops nothing.
    fn attribute(&mut self, records: Vec<EnvUseRead>) -> BTreeMap<Key, Option<EnvUse>> {
        let mut found = BTreeMap::new();
        for read in records {
            match read {
                EnvUseRead::Readable(record) => {
                    let key = (ThreadKey(record.thread_id.clone()), record.incarnation);
                    let Some(entry) = self.owned.incarnations.get(&key) else {
                        continue;
                    };
                    if env_key(record.provider, &record.env_name).as_ref() == Some(&entry.env) {
                        // One that cannot be read and names the environment stands.
                        found.entry(key).or_insert(Some(record));
                    } else {
                        found.insert(key, None);
                    }
                }
                EnvUseRead::Unreadable {
                    thread_id,
                    incarnation,
                    provider,
                    env_name,
                } => {
                    let key = match (&thread_id, incarnation) {
                        (Some(thread), Some(incarnation)) => {
                            Some((ThreadKey(thread.clone()), incarnation))
                        }
                        // The ledger gives an environment to one incarnation only.
                        _ => provider
                            .zip(env_name.as_deref())
                            .and_then(|(provider, name)| env_key(provider, name))
                            .and_then(|env| {
                                let mut entries = self.owned.incarnations.iter();
                                entries
                                    .find(|(_, entry)| entry.env == env)
                                    .map(|(key, _)| key.clone())
                            }),
                    };
                    if let Some(key) = key {
                        found.insert(key, None);
                    }
                    self.owned
                        .conditions
                        .push(Condition::UnreadableOwnershipRow {
                            table: "cloud_env_uses",
                            thread_id,
                            provider,
                            env_name,
                            op_id: None,
                        });
                }
            }
        }
        found
    }

    /// Takes up the environments of a restored ledger and their records. Their power is
    /// unknown until a list, and what the book of the process holds about them stays: it is
    /// newer than the records. A book that does not know a key takes its hold from the record.
    pub(super) fn track_restored(&mut self, records: Vec<EnvUseRead>) {
        self.restored = self.leases.clock().instant();
        let mut records = self.attribute(records);
        let keys: Vec<Key> = self.owned.incarnations.keys().cloned().collect();
        for key in keys {
            let known = self.leases.knows(&key);
            if !self.track(&key) {
                self.leases.retire(&key);
                continue;
            }
            let record = records.remove(&key);
            if let Some(Some(record)) = &record
                && !known
                && let Some(hold) = &record.hold
            {
                let age = self.leases.eff(self.restored).saturating_sub(hold.since_ns);
                let age = Duration::from_nanos(u64::try_from(age).unwrap_or_default());
                self.leases
                    .restore_hold(&key, hold_cause(hold), self.restored, age);
            }
            let state = self.leases.state_of(&key).unwrap_or_default();
            let Some(tracked) = self.idle.get_mut(&key) else {
                continue;
            };
            let persist = &mut tracked.persist;
            match record {
                None => {}
                Some(None) => persist.saved = Saved::Anomaly,
                Some(Some(record)) => {
                    let at_ns = record.last_used_at_ns;
                    persist.saved_use = state
                        .last_real_use
                        .filter(|used| self.leases.stamp(*used) <= at_ns);
                    persist.next_use_save = next_use_save(&self.leases, at_ns);
                    persist.saved = Saved::Row {
                        at_ns,
                        hold: record.hold,
                    };
                }
            }
            let save_now = match persist.saved {
                Saved::Anomaly => false,
                Saved::Missing => true,
                Saved::Row { .. } => {
                    state.live > 0
                        || persist.unsaved_use(&state).is_some()
                        || persist.hold_differs(&self.leases, &state)
                }
            };
            if save_now {
                self.marked.insert(key);
            }
        }
    }

    /// Makes the writes the step in progress marked. A stop is only seen once the step ended,
    /// so it does not come before them.
    pub(super) async fn save_marked(&mut self) {
        while let Some(key) = self.marked.pop_first() {
            if matches!(self.gate, Gate::Halted(_)) {
                self.marked.clear();
                return;
            }
            let waits = self.idle.get(&key).is_none_or(|tracked| {
                tracked.persist.pending.is_some() || tracked.persist.saved == Saved::Anomaly
            });
            if !waits {
                self.save_use(&key, false).await;
            }
        }
    }

    /// Makes the writes that are due by now, one after the other.
    pub(super) async fn save_due(&mut self) {
        let now = self.leases.clock().instant();
        let due: Vec<Key> = self
            .idle
            .iter()
            .filter(|(key, tracked)| {
                self.leases.state_of(key).is_some_and(|state| {
                    tracked
                        .persist
                        .due_at(&self.leases, &state, now)
                        .is_some_and(|at| at <= now)
                })
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in due {
            if matches!(self.gate, Gate::Halted(_)) {
                return;
            }
            self.save_use(&key, false).await;
        }
    }

    /// Writes the record of a tracked key once. `None` when there is nothing to write.
    async fn save_use(&mut self, key: &Key, leasing: bool) -> Option<Write> {
        let state = self.leases.state_of(key)?;
        let tracked = self.idle.get(key)?;
        let env = tracked.env.clone();
        let (new, covers) = tracked
            .persist
            .write_of(&self.ledger(), key, &state, leasing);
        let written = self.write_use(new).await;
        let now = self.leases.clock().instant();
        let written = match written {
            Ok(Ok(record)) => {
                if let Some(tracked) = self.idle.get_mut(key) {
                    tracked.persist.written(&self.leases, record, covers);
                }
                self.forget_retry_if_used(key);
                Write::Saved
            }
            Ok(Err(EnvUseRefusal::StaleEpoch)) => {
                self.halt(HaltCause::StaleEpoch).await;
                Write::Halted(HaltCause::StaleEpoch)
            }
            Ok(Err(EnvUseRefusal::NoIncarnation | EnvUseRefusal::IncarnationUnreadable)) => {
                self.quarantine(key.0.clone(), key.1, env);
                Write::Lost
            }
            Ok(Err(EnvUseRefusal::Unreadable)) => {
                if let Some(tracked) = self.idle.get_mut(key) {
                    tracked.persist.saved = Saved::Anomaly;
                    tracked.persist.pending = None;
                }
                Write::Unreadable
            }
            Err(StorageError::WriterClosed) => {
                self.halt(HaltCause::StorageClosed).await;
                Write::Halted(HaltCause::StorageClosed)
            }
            Ok(Err(EnvUseRefusal::NoRestore)) | Err(_) => {
                if let Some(tracked) = self.idle.get_mut(key) {
                    tracked.persist.failed(now);
                }
                Write::Pending
            }
        };
        self.noted(Noted::Saved);
        Some(written)
    }

    fn ledger(&self) -> Ledger<'_> {
        Ledger {
            leases: &self.leases,
            epoch: self.epoch,
            restored: self.restored,
        }
    }

    // `&mut` for the same reason as `record`.
    async fn write_use(
        &mut self,
        new: NewEnvUse,
    ) -> Result<Result<EnvUse, EnvUseRefusal>, StorageError> {
        #[cfg(test)]
        self.sync.use_record().await;
        blocking(&self.store, move |store| store.record_cloud_env_use(new)).await
    }

    /// Saves the record of a key that is about to be leased when it is too old: the lease is
    /// granted only after the commit, and what came meanwhile is judged again.
    pub(super) async fn save_before_lease(&mut self, key: &Key) -> Result<(), ControlRefusal> {
        #[cfg(test)]
        if self.sync.forget_saved()
            && let Some(tracked) = self.idle.get_mut(key)
        {
            tracked.persist = Persist::new();
        }
        let Some(tracked) = self.idle.get(key) else {
            return Ok(());
        };
        match tracked.persist.saved {
            Saved::Anomaly => return Ok(()),
            Saved::Row { at_ns, .. } if fresh(&self.leases, at_ns) => return Ok(()),
            Saved::Row { .. } | Saved::Missing => {}
        }
        let now = self.leases.clock().instant();
        let waits = tracked
            .persist
            .pending
            .is_some_and(|pending| pending.retry_at.is_none_or(|at| now < at));
        if waits {
            return Err(ControlRefusal::Storage);
        }
        match self.save_use(key, true).await {
            Some(Write::Halted(cause)) => return Err(ControlRefusal::Halted(cause)),
            Some(Write::Lost) => return Err(ControlRefusal::Quarantined),
            Some(Write::Pending) => return Err(ControlRefusal::Storage),
            Some(Write::Saved | Write::Unreadable) | None => {}
        }
        self.lease_check(key.0.0.clone(), key.1).await.map(drop)
    }

    /// The last writes of an actor that stops, unless it halted: one for each key whose record
    /// does not have its hold or a use, or that is leased. The book is read once: a note that
    /// came before that is saved. A write that fails is left at that.
    pub(super) async fn save_on_stop(&mut self) {
        if matches!(self.gate, Gate::Halted(_)) {
            return;
        }
        let book = self.leases.snapshot();
        let ledger = self.ledger();
        let writes: Vec<NewEnvUse> = self
            .idle
            .iter()
            .filter_map(|(key, tracked)| {
                let (state, persist) = (book.get(key)?, &tracked.persist);
                let unsaved = persist.saved != Saved::Anomaly
                    && (state.live > 0
                        || persist.unsaved_use(state).is_some()
                        || persist.hold_differs(ledger.leases, state));
                unsaved.then(|| persist.write_of(&ledger, key, state, false).0)
            })
            .collect();
        for new in writes {
            let _ = self.write_use(new).await;
            self.noted(Noted::Saved);
        }
    }

    /// The conditions about the record of a tracked key, as of `now`.
    pub(super) fn use_conditions(
        &self,
        key: &Key,
        persist: &Persist,
        env: &crate::cap::EnvKey,
        now: Duration,
    ) -> impl Iterator<Item = Condition> {
        let (thread, incarnation) = key.clone();
        let unreadable =
            (persist.saved == Saved::Anomaly).then(|| Condition::UseRecordUnreadable {
                thread: thread.clone(),
                incarnation,
                env: env.clone(),
            });
        let pending = persist.pending.map(|pending| Condition::UseRecordPending {
            thread,
            incarnation,
            env: env.clone(),
            pending_for: now.saturating_sub(pending.since),
        });
        unreadable.into_iter().chain(pending)
    }
}
