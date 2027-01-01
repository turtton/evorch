//! Putting unused environments to sleep, and the one timer of the actor.
//!
//! The actor tracks the environment of the last incarnation of every open lane that owns one.
//! Once it is known to be awake, has no lease, has nothing going on and was unused for 120
//! seconds, its gate is read, and a clear answer puts it to sleep. A gate that holds or cannot
//! be read is read again 5 minutes later. Nothing is woken for any of this.
//!
//! What was used when and what the gates said is in the [`LeaseBook`](super::LeaseBook) of
//! the process; what the actor knows of the power of an environment, and why it leaves one
//! alone, is its own. The same timer saves the use records (`uses`) and destroys what was
//! unused for days (`expiry`).

use std::collections::{BTreeMap, BTreeSet};
use std::future;
use std::time::Duration;

use cloud::{EnvState, EnvironmentId};

use super::start::{BindingRefusal, refusal_of};
use super::testing::Noted;
use super::uses::Persist;
use super::{Actor, Answer, ControlRefusal, Gate};
use crate::cap::{EnvKey, ThreadKey};
use crate::control::gate::{GateFailure, GateRead, HoldCause, Verdict, verdict};
use crate::control::lease::{Applied, Fence, GateInput, Key, KeyState, ProbeKind, after};
use crate::control::ownership::Ownership;
use crate::control::{AutoSleepOffReason, Condition};

/// How long an environment is unused before it is put to sleep.
const IDLE_AFTER: Duration = Duration::from_secs(120);
/// How long one read of a gate may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a hold lasts before it is marked overdue.
const OVERDUE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// What the actor knows of the power of an environment. The number changes with the state,
/// so that an answer can tell whether the state it was asked under still holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Power {
    Awake(u64),
    Asleep(u64),
    Unknown,
}

/// One environment that may be put to sleep.
#[derive(Debug)]
pub(super) struct Tracked {
    pub(super) env: EnvKey,
    pub(super) power: Power,
    /// A read of its gate is in flight.
    pub(super) probing: bool,
    /// No read is started for being unused before this.
    sleep_retry_at: Duration,
    /// Why it is left alone, whatever its gate says.
    pub(super) off: Option<AutoSleepOffReason>,
    pub(super) persist: Persist,
    /// The record of its destroy failed: only a reconcile tries again.
    pub(super) destroy_retry: bool,
    /// No destroy is looked at before this; `None` when it is too far ahead to be
    /// represented.
    pub(super) destroy_not_before: Option<Duration>,
}

impl Tracked {
    fn new(env: EnvKey) -> Self {
        Self {
            env,
            power: Power::Unknown,
            probing: false,
            sleep_retry_at: Duration::ZERO,
            off: None,
            persist: Persist::new(),
            destroy_retry: false,
            destroy_not_before: Some(Duration::ZERO),
        }
    }
}

/// One read of a gate in flight.
pub(super) struct Probing {
    key: Key,
    /// Of the book when the read started.
    fence: Fence,
    /// Of the awake state the read started under.
    awake: u64,
    kind: ProbeKind,
    /// A reconcile started it to try a failed record of a destroy again.
    reconciled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Adopt {
    /// The key is not tracked any more: nothing is applied.
    Drop,
    /// A clear answer about a state that has passed: it proves nothing.
    StaleClear,
    Take,
}

/// What becomes of the answer of a read. A hold is taken from a late answer too.
fn adopt(probe: &Probing, tracked: &BTreeMap<Key, Tracked>, verdict: &Verdict) -> Adopt {
    match tracked.get(&probe.key) {
        None => Adopt::Drop,
        Some(entry) if *verdict == Verdict::Clear && entry.power != Power::Awake(probe.awake) => {
            Adopt::StaleClear
        }
        Some(_) => Adopt::Take,
    }
}

/// Why an environment that was found unused is not put to sleep.
enum Rejected {
    /// For now.
    Later,
    /// Until a new actor, or a create or wake of it, says otherwise.
    Off(AutoSleepOffReason),
    /// It is not the lane's to put to sleep any more.
    Gone,
}

impl AutoSleepOffReason {
    /// How a lease is refused for an environment that is left alone for this.
    const fn refusal(self) -> ControlRefusal {
        match self {
            Self::NotCloud => ControlRefusal::NotCloud,
            Self::OtherProvider => ControlRefusal::OtherProvider,
            Self::NotOpened => ControlRefusal::NotOpened,
            Self::OwnershipUnproven => ControlRefusal::OwnershipUnproven,
            Self::Quarantined | Self::BindingUnreadable | Self::Mismatch => {
                ControlRefusal::Quarantined
            }
        }
    }
}

/// What the deadlines are judged by, taken once for every key of one pass.
pub(super) struct PassView {
    pub(super) now: Duration,
    /// When the ledger was restored: unused time is not counted from before it.
    restored: Duration,
    /// Changes may be sent.
    pub(super) open: bool,
    pub(super) busy: BTreeSet<EnvKey>,
    /// The environments a waiting start is about.
    pub(super) queued: BTreeSet<EnvKey>,
    pub(super) book: BTreeMap<Key, KeyState>,
}

impl PassView {
    /// The book of the key, when nothing keeps its environment from being looked at.
    fn quiet(&self, key: &Key, tracked: &Tracked) -> Option<&KeyState> {
        if !self.open
            || tracked.off.is_some()
            || tracked.probing
            || !matches!(tracked.power, Power::Awake(_))
            || self.busy.contains(&tracked.env)
            || self.queued.contains(&tracked.env)
        {
            return None;
        }
        self.book.get(key).filter(|state| state.live == 0)
    }

    /// When the environment was unused long enough.
    fn unused_at(&self, tracked: &Tracked, state: &KeyState) -> Option<Duration> {
        let used = state.last_real_use.unwrap_or_default().max(self.restored);
        after(used, IDLE_AFTER).map(|at| at.max(tracked.sleep_retry_at))
    }

    /// When a read of the gate is due, and why.
    fn due(&self, key: &Key, tracked: &Tracked) -> Option<(Duration, ProbeKind)> {
        let state = self.quiet(key, tracked)?;
        if state.gate.hold.is_some() || state.gate.retry_since.is_some() {
            return state.gate.reprobe_at.map(|at| (at, ProbeKind::Reprobe));
        }
        self.unused_at(tracked, state)
            .map(|at| (at, ProbeKind::Idle))
    }

    /// Whether the environment may be put to sleep now, given a clear gate.
    fn sleepable(&self, key: &Key, tracked: &Tracked) -> bool {
        self.quiet(key, tracked).is_some_and(|state| {
            state.gate.hold.is_none()
                && state.gate.retry_since.is_none()
                && self
                    .unused_at(tracked, state)
                    .is_some_and(|at| at <= self.now)
        })
    }
}

impl Actor {
    /// The environment of the incarnation, when it is one to be put to sleep: the last one of
    /// an open lane, owned, of this provider and not quarantined.
    fn trackable(&self, key: &Key) -> Option<EnvKey> {
        let (latest, entry) = self.latest(&key.0)?;
        (latest == key.1
            && entry.state == Ownership::Owned
            && !self.owned.quarantined_threads.contains(&key.0))
        .then(|| entry.env.clone())
    }

    /// Returns whether the key is tracked.
    pub(super) fn track(&mut self, key: &Key) -> bool {
        let Some(env) = self.trackable(key) else {
            return false;
        };
        self.idle
            .entry(key.clone())
            .or_insert_with(|| Tracked::new(env));
        self.leases.track(key);
        true
    }

    pub(super) fn untrack(&mut self, key: &Key) {
        self.idle.remove(key);
        self.leases.retire(key);
    }

    /// A create or wake of the environment took effect and left it in `state`.
    pub(super) fn used(&mut self, key: &Key, state: EnvState) {
        if !self.track(key) {
            return;
        }
        if let Some(tracked) = self.idle.get_mut(key) {
            tracked.off = None;
        }
        self.set_power(key, Some(state));
        // Also when it was left asleep: the days it is unused count from here.
        self.leases.touch(key);
        self.marked.insert(key.clone());
        self.noted(Noted::Adopted);
    }

    /// `None` when nothing is known.
    pub(super) fn set_power(&mut self, key: &Key, state: Option<EnvState>) {
        let Some(tracked) = self.idle.get_mut(key) else {
            return;
        };
        match (tracked.power, state) {
            (Power::Awake(_), Some(EnvState::Awake))
            | (Power::Asleep(_), Some(EnvState::Asleep)) => {}
            (_, Some(EnvState::Awake)) => {
                self.power_changes += 1;
                tracked.power = Power::Awake(self.power_changes);
            }
            (_, Some(EnvState::Asleep)) => {
                self.power_changes += 1;
                tracked.power = Power::Asleep(self.power_changes);
            }
            (_, None | Some(EnvState::Transitioning | EnvState::Failed | EnvState::Unknown)) => {
                tracked.power = Power::Unknown;
            }
        }
    }

    /// What an applied list shows of the tracked environments: the state of those it applies
    /// to, and nothing about those it found gone.
    pub(super) fn powered_by_list(&mut self, observed: &[(EnvKey, EnvState)], gone: &[EnvKey]) {
        let keys: BTreeMap<EnvKey, Key> = self
            .idle
            .iter()
            .map(|(key, tracked)| (tracked.env.clone(), key.clone()))
            .collect();
        let listed = observed.iter().map(|(env, state)| (env, Some(*state)));
        for (env, state) in listed.chain(gone.iter().map(|env| (env, None))) {
            if let Some(key) = keys.get(env) {
                self.set_power(key, state);
            }
        }
    }

    pub(super) fn view(&self) -> PassView {
        PassView {
            now: self.leases.clock().instant(),
            restored: self.restored,
            open: self.gate == Gate::Open && !*self.stop.borrow(),
            busy: self.busy(),
            queued: self
                .waiting
                .values()
                .map(|start| start.env.clone())
                .collect(),
            book: self.leases.snapshot(),
        }
    }

    /// When the timer is to fire next. Records are also saved before the first list; reads
    /// and destroys wait for it.
    pub(super) fn next_deadline(&self) -> Option<Duration> {
        if matches!(self.gate, Gate::Halted(_)) {
            return None;
        }
        let view = self.view();
        self.idle
            .iter()
            .flat_map(|(key, tracked)| {
                let save = view
                    .book
                    .get(key)
                    .and_then(|state| tracked.persist.due_at(&self.leases, state, view.now));
                let read = view.due(key, tracked).map(|(at, _)| at);
                let destroy = self.destroy_due(&view, key, tracked, false);
                [save, read, destroy]
            })
            .flatten()
            .min()
    }

    /// Makes the writes that are due, then starts the reads and destroys that are. A key
    /// that is due for both is looked at for its destroy first.
    pub(super) async fn tick(&mut self) {
        self.save_due().await;
        let view = self.view();
        let mut reads: Vec<(Key, ProbeKind)> = Vec::new();
        let mut destroys: Vec<Key> = Vec::new();
        for (key, tracked) in &self.idle {
            let destroy = self.destroy_due(&view, key, tracked, false);
            if destroy.is_some_and(|at| at <= view.now) {
                match tracked.power {
                    Power::Asleep(_) => destroys.push(key.clone()),
                    Power::Awake(_) => reads.push((key.clone(), ProbeKind::Destroy)),
                    Power::Unknown => {}
                }
            } else if let Some((at, kind)) = view.due(key, tracked)
                && at <= view.now
            {
                reads.push((key.clone(), kind));
            }
        }
        for (key, kind) in &reads {
            self.start_probe(key, *kind, &view, false);
        }
        debug_assert!(
            reads
                .iter()
                .all(|(key, _)| self.idle.get(key).is_some_and(|tracked| tracked.probing)),
            "a due key was left due"
        );
        for key in destroys {
            // The record of an earlier one may have halted the actor, or a stop arrived.
            if self.may_send().is_err() {
                return;
            }
            self.idle_destroy(&key, false).await;
        }
    }

    pub(super) fn start_probe(
        &mut self,
        key: &Key,
        kind: ProbeKind,
        view: &PassView,
        reconciled: bool,
    ) {
        let (Some(tracked), Some(state)) = (self.idle.get_mut(key), view.book.get(key)) else {
            return;
        };
        let Power::Awake(awake) = tracked.power else {
            return;
        };
        tracked.probing = true;
        let read = self
            .prober
            .read(&EnvironmentId::new(tracked.env.name.as_str()), key.1);
        let deadline = view.now.checked_add(PROBE_TIMEOUT);
        let timeout = deadline.map(|at| self.leases.clock().wait_until(at));
        let task = self.tasks.spawn(async move {
            let timeout = async {
                match timeout {
                    Some(timeout) => timeout.await,
                    None => future::pending().await,
                }
            };
            Answer::Gate(tokio::select! {
                biased;
                () = timeout => GateRead::Failed(GateFailure::TimedOut),
                read = read => read,
            })
        });
        self.probes.insert(
            task.id(),
            Probing {
                key: key.clone(),
                fence: state.fence(),
                awake,
                kind,
                reconciled,
            },
        );
        self.noted(Noted::Probe);
    }

    /// Applies the answer of a read, and puts the environment to sleep or destroys it when
    /// everything still allows that.
    pub(super) async fn probed(&mut self, probe: Probing, read: GateRead) {
        if let Some(tracked) = self.idle.get_mut(&probe.key) {
            tracked.probing = false;
        }
        let verdict = verdict(&read);
        let at = self.leases.clock().instant();
        match adopt(&probe, &self.idle, &verdict) {
            Adopt::Drop => {}
            Adopt::StaleClear => {
                let kind = probe.kind;
                self.leases
                    .apply_gate(&probe.key, GateInput::StaleClear { kind }, at);
                if kind == ProbeKind::Destroy {
                    self.hold_back_destroy(&probe.key);
                } else {
                    self.defer(&probe.key);
                }
            }
            Adopt::Take => {
                let input = GateInput::Probe {
                    verdict,
                    fence: probe.fence,
                    kind: probe.kind,
                };
                let applied = self.leases.apply_gate(&probe.key, input, at);
                if probe.kind == ProbeKind::Destroy {
                    // A failure does not keep a destroy, and was not checked against the
                    // start of the read as a clear answer was.
                    let proceed = applied == Applied::Cleared
                        || (applied == Applied::Retrying
                            && self.leases.fence(&probe.key) == Some(probe.fence));
                    if proceed {
                        self.idle_destroy(&probe.key, probe.reconciled).await;
                    } else {
                        self.hold_back_destroy(&probe.key);
                    }
                } else if applied == Applied::Cleared {
                    self.auto_sleep(&probe.key).await;
                } else {
                    self.defer(&probe.key);
                }
            }
        }
        // The same deadline must not be due again at once, or the timer would spin.
        debug_assert!(
            self.idle.get(&probe.key).is_none_or(|tracked| {
                let view = self.view();
                if probe.kind == ProbeKind::Destroy {
                    let due = self.destroy_due(&view, &probe.key, tracked, false);
                    due.is_none_or(|due| due > at)
                } else {
                    view.due(&probe.key, tracked)
                        .is_none_or(|(due, kind)| kind != probe.kind || due > at)
                }
            }),
            "an answered key is due again"
        );
        self.noted(Noted::Answer);
    }

    /// Nothing was sent for the key: it is not looked at again for being unused until the
    /// wait has passed once more.
    pub(super) fn defer(&mut self, key: &Key) {
        if let Some(retry_at) = after(self.leases.clock().instant(), IDLE_AFTER)
            && let Some(tracked) = self.idle.get_mut(key)
        {
            tracked.sleep_retry_at = tracked.sleep_retry_at.max(retry_at);
        }
    }

    fn may_sleep(&self, key: &Key) -> bool {
        let view = self.view();
        self.idle
            .get(key)
            .is_some_and(|tracked| view.sleepable(key, tracked))
    }

    /// Puts an environment whose gate was just found clear to sleep.
    async fn auto_sleep(&mut self, key: &Key) {
        let fence = self.leases.fence(key);
        if !self.may_sleep(key) {
            return self.defer(key);
        }
        match self.auto_target(key).await {
            // Judged again: a lease, a note or a stop may have come while the binding was read.
            Ok(env) => {
                if self.leases.fence(key) == fence && self.may_sleep(key) {
                    return self.send_sleep(key.clone(), env, None);
                }
            }
            Err(Rejected::Later) => {}
            Err(Rejected::Off(reason)) => {
                if let Some(tracked) = self.idle.get_mut(key) {
                    tracked.off = Some(reason);
                }
            }
            Err(Rejected::Gone) => self.untrack(key),
        }
        self.defer(key);
    }

    /// The environment a sleep of the actor's own may be sent to.
    async fn auto_target(&mut self, key: &Key) -> Result<EnvKey, Rejected> {
        let (_, incarnation, env) = match self.sleep_target(key.0.0.clone()).await {
            Ok(target) => target,
            Err(BindingRefusal::Unreadable) => {
                return Err(Rejected::Off(AutoSleepOffReason::BindingUnreadable));
            }
            Err(BindingRefusal::Refused(refusal)) => {
                return Err(match refusal {
                    ControlRefusal::Closed | ControlRefusal::Ended => Rejected::Gone,
                    ControlRefusal::NotCloud => Rejected::Off(AutoSleepOffReason::NotCloud),
                    ControlRefusal::OtherProvider => {
                        Rejected::Off(AutoSleepOffReason::OtherProvider)
                    }
                    ControlRefusal::NotOpened => Rejected::Off(AutoSleepOffReason::NotOpened),
                    ControlRefusal::OwnershipUnproven => {
                        Rejected::Off(AutoSleepOffReason::OwnershipUnproven)
                    }
                    ControlRefusal::Quarantined => Rejected::Off(AutoSleepOffReason::Quarantined),
                    // Busy, a storage that failed this once, or a halt.
                    _ => Rejected::Later,
                });
            }
        };
        let tracked = self.idle.get(key);
        if incarnation != key.1 || tracked.is_none_or(|tracked| tracked.env != env) {
            return Err(Rejected::Off(AutoSleepOffReason::Mismatch));
        }
        Ok(env)
    }

    /// Whether a lease may be granted on the incarnation, from memory alone.
    pub(super) async fn lease_check(
        &mut self,
        thread_id: String,
        incarnation: u32,
    ) -> Result<Key, ControlRefusal> {
        self.may_send()?;
        let thread = ThreadKey(thread_id);
        let (latest, entry) = self.latest(&thread).ok_or(ControlRefusal::NotOpened)?;
        if latest != incarnation {
            return Err(ControlRefusal::Quarantined);
        }
        if let Some(refusal) = refusal_of(entry.state) {
            return Err(refusal);
        }
        let env = entry.env.clone();
        if self.owned.quarantined_threads.contains(&thread) {
            return Err(ControlRefusal::Quarantined);
        }
        let key = (thread, incarnation);
        let tracked = self.idle.get(&key);
        if let Some(reason) = tracked.and_then(|tracked| tracked.off) {
            return Err(reason.refusal());
        }
        let awake = tracked.is_some_and(|tracked| matches!(tracked.power, Power::Awake(_)));
        if self.sessions_closed(&env, incarnation) {
            return Err(ControlRefusal::SessionsClosed);
        }
        if self.busy().contains(&env) || self.waiting.values().any(|start| start.env == env) {
            return Err(ControlRefusal::Busy);
        }
        if !awake {
            return Err(ControlRefusal::NotAwake);
        }
        Ok(key)
    }

    /// Drops the reads whose tasks were ended.
    pub(super) fn abandon_probes(&mut self) {
        self.probes.clear();
        for tracked in self.idle.values_mut() {
            tracked.probing = false;
        }
    }

    /// The conditions about the tracked environments, as of now.
    pub(super) fn idle_conditions(&self) -> Vec<Condition> {
        let now = self.leases.clock().instant();
        let book = self.leases.snapshot();
        let mut conditions = Vec::new();
        for (key, tracked) in &self.idle {
            let (thread, incarnation) = key.clone();
            let env = tracked.env.clone();
            conditions.extend(self.use_conditions(key, &tracked.persist, &env, now));
            if tracked.destroy_retry {
                conditions.push(Condition::IdleDestroyUnrecorded {
                    thread: thread.clone(),
                    incarnation,
                    env: env.clone(),
                });
            }
            if let Some(reason) = tracked.off {
                conditions.push(Condition::AutoSleepOff {
                    thread: thread.clone(),
                    incarnation,
                    env: env.clone(),
                    reason,
                });
            }
            let Some(state) = book.get(key) else {
                continue;
            };
            if let Some(record) = &state.gate.hold {
                let held_for = now
                    .saturating_sub(record.since)
                    .saturating_add(record.carried);
                let overdue = held_for >= OVERDUE_AFTER;
                let (thread, env) = (thread.clone(), env.clone());
                conditions.push(match record.cause.clone() {
                    HoldCause::Unfinished(call_id) => Condition::GateHeld {
                        thread,
                        incarnation,
                        env,
                        call_id,
                        held_for,
                        overdue,
                    },
                    HoldCause::Anomaly { kind, holder } => Condition::ExecutionRecordAnomaly {
                        thread,
                        incarnation,
                        env,
                        kind,
                        call_id: holder,
                        held_for,
                        overdue,
                    },
                });
            }
            if let Some(since) = state.gate.retry_since {
                conditions.push(Condition::GateReadRetrying {
                    thread,
                    incarnation,
                    env,
                    retrying_for: now.saturating_sub(since),
                });
            }
        }
        conditions
    }
}

#[cfg(test)]
mod tests {
    use config::CloudProviderKind;

    use super::*;
    use cloud::EnvironmentName;

    fn key(incarnation: u32) -> Key {
        (ThreadKey("thread".into()), incarnation)
    }

    fn tracked(power: Power) -> Tracked {
        let mut tracked = Tracked::new(EnvKey {
            provider: CloudProviderKind::Local,
            name: EnvironmentName::new("env").unwrap(),
        });
        tracked.power = power;
        tracked
    }

    // T5(f)
    // Given: a read of an earlier incarnation, and reads of a tracked one before and after its
    // state changed
    // When: their answers are judged
    // Then: the first is dropped, a clear answer about a passed state proves nothing and a
    // hold is taken all the same
    #[test]
    fn late_answers_are_judged_by_what_is_tracked_now() {
        let probe = Probing {
            key: key(1),
            fence: Fence::default(),
            awake: 1,
            kind: ProbeKind::Idle,
            reconciled: false,
        };
        let hold = verdict(&GateRead::Missing);
        let next_generation = BTreeMap::from([(key(2), tracked(Power::Awake(1)))]);
        for answer in [&Verdict::Clear, &hold, &Verdict::Retry] {
            assert_eq!(adopt(&probe, &next_generation, answer), Adopt::Drop);
        }

        let unchanged = BTreeMap::from([(key(1), tracked(Power::Awake(1)))]);
        assert_eq!(adopt(&probe, &unchanged, &Verdict::Clear), Adopt::Take);

        for power in [Power::Awake(2), Power::Asleep(2), Power::Unknown] {
            let changed = BTreeMap::from([(key(1), tracked(power))]);
            assert_eq!(adopt(&probe, &changed, &Verdict::Clear), Adopt::StaleClear);
            assert_eq!(adopt(&probe, &changed, &hold), Adopt::Take);
            assert_eq!(adopt(&probe, &changed, &Verdict::Retry), Adopt::Take);
        }
    }
}
