//! Per-profile limit on in-flight inference requests (`providers.<name>.max_concurrent_requests`).
//!
//! One [`ProviderCapacity`] is owned by one core and shared by every model the core composes,
//! so the limit counts across projects, roles and models. The key is the profile name. The
//! registry lives in memory only: nothing about a slot is persisted or restored.
//!
//! One slot is one outer call into the profile's client ([`CapacityClient`]). A slot is held
//! until the response, the failure, or the end of the stream. Waiting for a slot never turns
//! into a provider failure, a cooldown or a fallback.
//!
//! A profile that has the Agent SDK client (see
//! [`config::ProviderProfileConfig::has_subscription_clients`]) hands slots out in arrival
//! order: a waiter queues a ticket, and a returned slot is given to the head ticket under the
//! registry lock, so nobody who arrives later (a follow-up, a new run, a prediction) overtakes it.
//! Any other profile keeps the plain race: every returned slot wakes all waiters and the first
//! to run takes it. Which of the two a profile gets follows the last applied configuration only.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use async_trait::async_trait;
use event_bus::{Event, EventBus, LifecycleEvent, RequestPurpose, RunActivity};
use futures_util::Stream;
use providers::{
    ChatRequest, ChatResponse, CodexModelInfo, CompactionResult, Compactor, DeltaStream,
    HostedWebSearch, HostedWebSearchError, HostedWebSearchRequest, HostedWebSearchResponse,
    ImageGeneration, ImageGenerationError, ImageGenerationRequest, ImageGenerationResponse,
    ProviderAuth, ProviderCapabilities, ProviderClient, ProviderError, SideQuestion, StreamEvent,
};
use tokio::sync::{Notify, watch};

#[derive(Default)]
struct Bucket {
    limit: Option<NonZeroU32>,
    /// Slots taken, plus slots given to a ticket whose waiter has not taken them yet.
    in_use: u32,
    wake: Arc<Notify>,
    /// The applied configuration makes the profile SDK-capable: slots go in arrival order.
    sdk: bool,
    /// Tickets without a slot, in arrival order (kept in every mode; only an ordered bucket
    /// acts on the order).
    waiting: VecDeque<u64>,
    /// Tickets given a slot that their waiter has not taken yet. The slot is already in `in_use`.
    granted: BTreeSet<u64>,
    /// After a profile stops being SDK-capable: waiting tickets up to this one still go first,
    /// in order. `None` when no such drain is going on.
    protect_through: Option<u64>,
}

impl Bucket {
    fn has_room(&self) -> bool {
        self.limit.is_none_or(|limit| self.in_use < limit.get())
    }

    fn ordered(&self) -> bool {
        self.sdk || self.protect_through.is_some()
    }

    /// Whether a request that has no ticket may take a slot now: nobody queued may be overtaken.
    fn newcomer_may_take(&self) -> bool {
        self.has_room() && (!self.ordered() || self.waiting.is_empty())
    }

    /// Gives free slots to the head tickets that must go first, in order, and ends a drain whose
    /// protected tickets are all gone. Returns whether the waiters have to be woken. A no-op for
    /// a bucket that is not ordered.
    fn dispatch(&mut self) -> bool {
        let mut woke = false;
        while let Some(&head) = self.waiting.front()
            && (self.sdk || self.protect_through.is_some_and(|through| head <= through))
            && self.has_room()
        {
            self.waiting.pop_front();
            self.granted.insert(head);
            self.in_use += 1;
            woke = true;
        }
        if let Some(through) = self.protect_through
            && !self.waiting.front().is_some_and(|&head| head <= through)
        {
            // The drain is over: whoever waits now races again as in any other bucket.
            self.protect_through = None;
            woke |= self.has_room() && !self.waiting.is_empty();
        }
        woke
    }

    /// Applies a configuration to the bucket. `sdk` is `None` to leave the mode alone. Returns
    /// whether the waiters have to be woken.
    fn reconfigure(&mut self, limit: Option<NonZeroU32>, sdk: Option<bool>) -> bool {
        let mut woke = false;
        if self.limit != limit {
            self.limit = limit;
            woke = true;
        }
        if let Some(sdk) = sdk
            && sdk != self.sdk
        {
            self.sdk = sdk;
            // Becoming SDK-capable keeps the waiting order as it is. Leaving it protects exactly
            // the tickets that wait now.
            self.protect_through = if sdk {
                None
            } else {
                self.waiting.back().copied()
            };
            woke = true;
        }
        self.dispatch() | woke
    }
}

#[derive(Default)]
struct State {
    buckets: BTreeMap<String, Bucket>,
    next_ticket: u64,
    /// Runs whose Agent request is blocked on a slot right now, with how many requests.
    waiting: BTreeMap<String, usize>,
    /// Runs whose first request is held back by their profile's quota stop, with that profile.
    quota_waiting: BTreeMap<String, String>,
    quota: QuotaStops,
}

/// The quota stop rules the core applied and the profiles they stop now. Memory only: nothing
/// here is persisted or restored.
#[derive(Default)]
struct QuotaStops {
    /// The applied configuration of every profile that has a stop rule.
    applied: BTreeMap<String, Arc<config::ProviderProfileConfig>>,
    /// Changes with every applied configuration, so a verdict computed on an older one is refused.
    version: u64,
    /// Profiles stopped now, with the reason.
    stopped: BTreeMap<String, String>,
}

/// What a stop verdict depends on: the thresholds, where quota is read, the credential, and
/// whether quota is read at all (an Agent SDK profile is not).
fn same_stop_source(a: &config::ProviderProfileConfig, b: &config::ProviderProfileConfig) -> bool {
    a.stop_at_quota_used_percent == b.stop_at_quota_used_percent
        && a.stop_below_balance_usd == b.stop_below_balance_usd
        && a.provider_type == b.provider_type
        && a.base_url == b.base_url
        && a.credential == b.credential
        && a.quota_supported() == b.quota_supported()
}

struct Shared {
    state: Mutex<State>,
    applied_changed: watch::Sender<u64>,
    /// Counts the changes of the stopped set: it is sent only when the set really changed.
    stops_changed: watch::Sender<u64>,
    /// Counts the changes of the runs held back by a quota stop.
    quota_waiting_changed: watch::Sender<u64>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            applied_changed: watch::channel(0).0,
            stops_changed: watch::channel(0).0,
            quota_waiting_changed: watch::channel(0).0,
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The registry of in-flight requests per profile, shared by cloning.
#[derive(Clone, Default)]
pub struct ProviderCapacity {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ProviderCapacity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ProviderCapacity")
    }
}

/// Who is told when a request has to wait: the run it belongs to and the bus to announce on.
#[derive(Clone, Copy)]
pub(crate) struct WaitReport<'a> {
    pub(crate) run_id: &'a str,
    pub(crate) bus: &'a EventBus,
}

/// Applies the limit on resident Claude Agent SDK sessions that `config` declares
/// (`backend.max_resident_sessions`, one value for the whole core) to the core's own count of
/// them. Only the core calls this, from the two places where it applies its configuration: at
/// startup before any run is restored, and after a reload that succeeded (every replacement
/// built). Composing a model or a registry over some other configuration (an evaluation's) never
/// does: those are values, and this is the core's state. The limit lives beside the count of the
/// sessions, so a run that is restored or continued later asks for its place under the limit in
/// force then; a lowered limit cancels no session and only refuses new ones.
pub fn apply_resident_session_limit(config: &config::Config) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if providers::provider::claude_agent_sdk::PLATFORM_ENABLED {
        match config.resident_session_limit() {
            Ok(limit) => providers::provider::claude_agent_sdk::set_max_resident_sessions(limit),
            Err(error) => {
                tracing::warn!(%error, "the limit on resident SDK sessions is not applied");
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = config;
}

impl ProviderCapacity {
    /// A registry with no limits.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry holding the limits `config` declares.
    #[must_use]
    pub fn from_config(config: &config::Config) -> Self {
        let capacity = Self::new();
        capacity.apply_config(config);
        capacity
    }

    /// Replaces every limit with the one `config` declares, and with it whether the profile is
    /// SDK-capable (its slots then go in arrival order). A profile the config no longer
    /// has becomes unlimited and not SDK-capable, but its bucket and its in-flight count stay,
    /// so a profile that is removed and added again never splits its count. Work in flight is
    /// never cut: a lowered limit only holds back new slots until the count is under it. Those
    /// who already wait on a profile that stops being SDK-capable, or loses its limit, still get
    /// their slots first and in order. All buckets change in one step.
    pub fn apply_config(&self, config: &config::Config) {
        let entries: BTreeMap<String, (Option<NonZeroU32>, Option<bool>)> = config
            .providers
            .iter()
            .map(|(name, profile)| {
                (
                    name.clone(),
                    (
                        profile.max_concurrent_requests,
                        Some(profile.has_subscription_clients()),
                    ),
                )
            })
            .collect();
        self.apply_buckets(&entries, Some(false));
        self.apply_stop_rules(config);
    }

    /// Applies the quota stop rules `config` declares, which are the only rules a verdict is
    /// judged on until the next call. The profiles that keep the same thresholds, endpoint and
    /// credential keep their stop; the rest start open. Only the core calls this, from the two
    /// places where it applies its configuration (startup and a reload that succeeded).
    fn apply_stop_rules(&self, config: &config::Config) {
        let (version, stops_changed) = {
            let mut state = self.shared.lock();
            let quota = &mut state.quota;
            let applied: BTreeMap<String, Arc<config::ProviderProfileConfig>> = config
                .providers
                .iter()
                .filter(|(_, profile)| profile.has_stop_rule())
                .map(|(name, profile)| (name.clone(), Arc::new(profile.clone())))
                .collect();
            let previous = std::mem::take(&mut quota.applied);
            let stopped_before = quota.stopped.len();
            quota
                .stopped
                .retain(|name, _| match (previous.get(name), applied.get(name)) {
                    (Some(before), Some(after)) => same_stop_source(before, after),
                    _ => false,
                });
            let stops_changed = quota.stopped.len() != stopped_before;
            quota.applied = applied;
            quota.version += 1;
            (quota.version, stops_changed)
        };
        if stops_changed {
            self.shared.stops_changed.send_modify(|count| *count += 1);
        }
        self.shared.applied_changed.send_replace(version);
    }

    /// The applied stop rules with the version they carry, read in one step.
    #[must_use]
    pub fn applied_stop_profiles(
        &self,
    ) -> (u64, BTreeMap<String, Arc<config::ProviderProfileConfig>>) {
        let state = self.shared.lock();
        (state.quota.version, state.quota.applied.clone())
    }

    /// Replaces the stopped profiles with `stopped`, judged on the rules of `version`. Returns
    /// false and changes nothing when the rules were replaced since: a verdict computed on
    /// older thresholds is never adopted. Names without an applied rule are dropped.
    #[must_use]
    pub fn replace_quota_stops(&self, version: u64, stopped: BTreeMap<String, String>) -> bool {
        let mut state = self.shared.lock();
        if state.quota.version != version {
            return false;
        }
        let quota = &mut state.quota;
        let stopped: BTreeMap<String, String> = stopped
            .into_iter()
            .filter(|(name, _)| quota.applied.contains_key(name))
            .collect();
        let changed = quota.stopped != stopped;
        quota.stopped = stopped;
        drop(state);
        if changed {
            self.shared.stops_changed.send_modify(|count| *count += 1);
        }
        true
    }

    /// Follows the version of the applied stop rules.
    #[must_use]
    pub fn subscribe_applied(&self) -> watch::Receiver<u64> {
        self.shared.applied_changed.subscribe()
    }

    /// Why a new run avoids `profile` now, when its quota rule stops it.
    #[must_use]
    pub fn quota_stop(&self, profile: &str) -> Option<String> {
        self.shared.lock().quota.stopped.get(profile).cloned()
    }

    /// The hold on a new run's first request while `profile` is stopped by its quota rule, or
    /// `None` when it is not stopped. The stopped set is followed from before it is read, so a
    /// change in between is never missed by [`QuotaHold::changed`].
    #[must_use]
    pub fn quota_hold(&self, profile: &str) -> Option<QuotaHold> {
        let changes = self.shared.stops_changed.subscribe();
        let applied = self.shared.applied_changed.subscribe();
        let reason = self.quota_stop(profile)?;
        Some(QuotaHold {
            capacity: self.clone(),
            profile: profile.to_owned(),
            reason,
            changes,
            applied,
        })
    }

    /// How many runs are held back by a quota stop now, per profile. Memory only.
    #[must_use]
    pub fn quota_waiting(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for profile in self.shared.lock().quota_waiting.values() {
            *counts.entry(profile.clone()).or_default() += 1;
        }
        counts
    }

    /// Whether the first request of `run_id` is held back by a quota stop.
    #[must_use]
    pub fn is_quota_waiting(&self, run_id: &str) -> bool {
        self.shared.lock().quota_waiting.contains_key(run_id)
    }

    /// Follows the runs held back by a quota stop: the value changes when one starts or ends.
    #[must_use]
    pub fn subscribe_quota_waiting(&self) -> watch::Receiver<u64> {
        self.shared.quota_waiting_changed.subscribe()
    }

    /// Whether a request that arrives now could take a slot of `profile`: one is free and, in a
    /// bucket that hands slots out in order, nobody is queued ahead. Nothing is reserved.
    #[must_use]
    pub fn has_room(&self, profile: &str) -> bool {
        self.shared
            .lock()
            .buckets
            .get(profile)
            .is_none_or(Bucket::newcomer_may_take)
    }

    /// Whether a new run chooses its first member among the chain's, rather than taking the
    /// resolver's own: some profile has a request limit or a quota stop rule.
    #[must_use]
    pub fn selects_initial_member(&self) -> bool {
        self.has_limits() || self.has_stop_rules()
    }

    /// Whether any profile has an applied quota stop rule.
    #[must_use]
    pub fn has_stop_rules(&self) -> bool {
        !self.shared.lock().quota.applied.is_empty()
    }

    /// Gives `profile` the limit `limit` without a config, for tests of this crate.
    #[cfg(test)]
    pub(crate) fn set_limit_for_test(&self, profile: &str, limit: u32) {
        self.apply_limits(&BTreeMap::from([(
            profile.to_owned(),
            NonZeroU32::new(limit),
        )]));
    }

    /// Applies the limits only, leaving every mode as it is.
    #[cfg(test)]
    fn apply_limits(&self, limits: &BTreeMap<String, Option<NonZeroU32>>) {
        let entries: BTreeMap<_, _> = limits
            .iter()
            .map(|(name, limit)| (name.clone(), (*limit, None)))
            .collect();
        self.apply_buckets(&entries, None);
    }

    /// Changes the limit and, with `Some`, the mode of every bucket in one lock section, so
    /// nobody sees half of a configuration. `entries` maps a profile to its limit and mode
    /// (`None` keeps the mode); a bucket not in `entries` becomes unlimited and gets `absent` as
    /// its mode (`None` keeps it). The buckets to wake are woken after the lock is released.
    fn apply_buckets(
        &self,
        entries: &BTreeMap<String, (Option<NonZeroU32>, Option<bool>)>,
        absent: Option<bool>,
    ) {
        let mut woken = Vec::new();
        {
            let mut state = self.shared.lock();
            for (name, bucket) in &mut state.buckets {
                if !entries.contains_key(name) && bucket.reconfigure(None, absent) {
                    woken.push(Arc::clone(&bucket.wake));
                }
            }
            for (name, (limit, sdk)) in entries {
                let bucket = state.buckets.entry(name.clone()).or_default();
                if bucket.reconfigure(*limit, *sdk) {
                    woken.push(Arc::clone(&bucket.wake));
                }
            }
        }
        for wake in woken {
            wake.notify_waiters();
        }
    }

    /// Whether any profile has a limit now. Without one a request can never wait.
    #[must_use]
    pub fn has_limits(&self) -> bool {
        self.shared
            .lock()
            .buckets
            .values()
            .any(|bucket| bucket.limit.is_some())
    }

    /// Whether both handles are the same registry.
    #[must_use]
    pub fn same_registry(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Takes a slot of `profile` if one is free and nobody queued is overtaken. The check and
    /// the count change are one step.
    #[must_use]
    pub fn try_acquire(&self, profile: &str) -> Option<CapacityGuard> {
        let mut state = self.shared.lock();
        let bucket = state.buckets.entry(profile.to_owned()).or_default();
        bucket.newcomer_may_take().then(|| {
            bucket.in_use += 1;
            self.guard(profile)
        })
    }

    fn guard(&self, profile: &str) -> CapacityGuard {
        CapacityGuard {
            capacity: self.clone(),
            profile: profile.to_owned(),
        }
    }

    /// Waits for a slot of `profile`. Dropping the future leaves nothing behind. `report`
    /// names the run to show as waiting while the slot is not free.
    pub(crate) async fn acquire(
        &self,
        profile: &str,
        report: Option<WaitReport<'_>>,
    ) -> CapacityGuard {
        let mut registration = None;
        let mut ticket: Option<Ticket<'_>> = None;
        loop {
            let wake = {
                let mut state = self.shared.lock();
                Arc::clone(&state.buckets.entry(profile.to_owned()).or_default().wake)
            };
            // Subscribed before the check: a slot returned in between wakes this very wait.
            let mut notified = std::pin::pin!(wake.notified());
            notified.as_mut().enable();
            if self.take_or_queue(profile, &mut ticket) {
                return self.guard(profile);
            }
            if registration.is_none() {
                registration = report.map(|report| WaitRegistration::begin(self, report));
            }
            notified.await;
        }
    }

    /// One look at the bucket for a request that waits for a slot, under the lock. Takes the
    /// slot (true) when a newcomer may, when the ticket was given one, or, in a bucket that is
    /// not ordered, when one is free. Otherwise the request queues, once, with a ticket.
    fn take_or_queue<'a>(&'a self, profile: &'a str, ticket: &mut Option<Ticket<'a>>) -> bool {
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        let bucket = state.buckets.entry(profile.to_owned()).or_default();
        let mut woken = None;
        let taken = 'look: {
            let id = match ticket.as_ref() {
                Some(ticket) => ticket.id,
                None => {
                    if bucket.newcomer_may_take() {
                        bucket.in_use += 1;
                        break 'look true;
                    }
                    let id = state.next_ticket;
                    state.next_ticket += 1;
                    bucket.waiting.push_back(id);
                    if bucket.dispatch() {
                        woken = Some(Arc::clone(&bucket.wake));
                    }
                    *ticket = Some(Ticket {
                        capacity: self,
                        profile,
                        id,
                        settled: false,
                    });
                    id
                }
            };
            let settled = if bucket.granted.remove(&id) {
                true
            } else if !bucket.ordered() && bucket.has_room() {
                bucket.waiting.retain(|&waiting| waiting != id);
                bucket.in_use += 1;
                true
            } else {
                false
            };
            if settled && let Some(ticket) = ticket.as_mut() {
                // A field write under the lock: the ticket is dropped only after it is released.
                ticket.settled = true;
            }
            settled
        };
        drop(guard);
        if let Some(wake) = woken {
            wake.notify_waiters();
        }
        taken
    }

    /// Whether an Agent request of `run_id` is blocked on a slot.
    #[must_use]
    pub fn is_waiting(&self, run_id: &str) -> bool {
        self.shared.lock().waiting.contains_key(run_id)
    }

    /// Whether an Agent request of `run_id` is held back on this registry's behalf: blocked on a
    /// slot, or its first request held while the profile is stopped by its quota rule. Both
    /// show as waiting for the provider.
    #[must_use]
    pub fn is_held_back(&self, run_id: &str) -> bool {
        let shared = self.shared.lock();
        shared.waiting.contains_key(run_id) || shared.quota_waiting.contains_key(run_id)
    }

    /// Whether `profile` hands its slots out in arrival order now: it is SDK-capable by the
    /// applied configuration, or still serves the waiters it had when it stopped being so.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    #[must_use]
    pub fn serves_in_order(&self, profile: &str) -> bool {
        self.shared
            .lock()
            .buckets
            .get(profile)
            .is_some_and(Bucket::ordered)
    }

    /// Slots of `profile` in use now.
    #[doc(hidden)]
    #[must_use]
    pub fn in_use(&self, profile: &str) -> u32 {
        self.shared
            .lock()
            .buckets
            .get(profile)
            .map_or(0, |bucket| bucket.in_use)
    }
}

/// A waiter's place in the queue of its bucket. Dropping it before the slot is taken takes the
/// waiter out again; if the slot was already given, the slot is returned.
struct Ticket<'a> {
    capacity: &'a ProviderCapacity,
    profile: &'a str,
    id: u64,
    /// Set under the lock when the waiter took its slot.
    settled: bool,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let wake = {
            let mut state = self.capacity.shared.lock();
            let Some(bucket) = state.buckets.get_mut(self.profile) else {
                return;
            };
            if bucket.granted.remove(&self.id) {
                // A given slot nobody took is returned like any other.
                bucket.in_use = bucket.in_use.saturating_sub(1);
                bucket.dispatch();
                Some(Arc::clone(&bucket.wake))
            } else {
                bucket.waiting.retain(|&waiting| waiting != self.id);
                bucket.dispatch().then(|| Arc::clone(&bucket.wake))
            }
        };
        if let Some(wake) = wake {
            wake.notify_waiters();
        }
    }
}

/// One slot. Dropping it frees the slot and wakes the waiters of its profile.
#[must_use = "a slot is held only while its guard is alive"]
pub struct CapacityGuard {
    capacity: ProviderCapacity,
    profile: String,
}

impl CapacityGuard {
    pub(crate) fn profile(&self) -> &str {
        &self.profile
    }
}

impl Drop for CapacityGuard {
    fn drop(&mut self) {
        let wake = {
            let mut state = self.capacity.shared.lock();
            state.buckets.get_mut(&self.profile).map(|bucket| {
                bucket.in_use = bucket.in_use.saturating_sub(1);
                bucket.dispatch();
                Arc::clone(&bucket.wake)
            })
        };
        if let Some(wake) = wake {
            wake.notify_waiters();
        }
    }
}

/// A slot taken for a run's first request when it was chosen, handed to that request alone.
/// Whoever holds it is the only one who can use that slot.
#[doc(hidden)]
#[must_use = "a reservation holds a slot until it is used or dropped"]
pub struct ProviderReservation {
    guard: CapacityGuard,
}

impl ProviderReservation {
    pub(crate) fn new(guard: CapacityGuard) -> Self {
        Self { guard }
    }

    /// The slot, if it belongs to `profile` of `capacity`. Otherwise the reservation is
    /// dropped here, which frees it.
    pub(crate) fn claim(self, capacity: &ProviderCapacity, profile: &str) -> Option<CapacityGuard> {
        (self.guard.capacity.same_registry(capacity) && self.guard.profile() == profile)
            .then_some(self.guard)
    }
}

/// A new run's first request held back because its profile is stopped by its quota rule. It
/// holds nothing: the run waits in its own loop, and this only says why and when to look again.
#[doc(hidden)]
pub struct QuotaHold {
    capacity: ProviderCapacity,
    profile: String,
    reason: String,
    changes: watch::Receiver<u64>,
    applied: watch::Receiver<u64>,
}

impl QuotaHold {
    /// The stopped profile.
    #[must_use]
    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// Why the profile is stopped.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// Resolves when the set of stopped profiles changed, or a configuration was applied (a
    /// reload, which can take the run's member out of its chain without touching the stop),
    /// since this hold was taken.
    pub async fn changed(&mut self) {
        let ended = tokio::select! {
            result = self.changes.changed() => result.is_err(),
            result = self.applied.changed() => result.is_err(),
        };
        if ended {
            std::future::pending::<()>().await;
        }
    }

    /// Shows `run_id` as held back by this stop until the returned value is dropped, and says so
    /// on `bus`. Only the agent loop registers a run.
    #[must_use = "the run shows as held back only while the registration is alive"]
    pub(crate) fn register(&self, run_id: &str, bus: Arc<EventBus>) -> QuotaWaitRegistration {
        self.capacity
            .shared
            .lock()
            .quota_waiting
            .insert(run_id.to_owned(), self.profile.clone());
        self.capacity
            .shared
            .quota_waiting_changed
            .send_modify(|count| *count += 1);
        announce(WaitReport { run_id, bus: &bus });
        QuotaWaitRegistration {
            capacity: self.capacity.clone(),
            run_id: run_id.to_owned(),
            bus,
        }
    }
}

/// The end of a [`QuotaHold::register`]: dropping it removes the run from the held-back set.
#[doc(hidden)]
pub struct QuotaWaitRegistration {
    capacity: ProviderCapacity,
    run_id: String,
    bus: Arc<EventBus>,
}

impl Drop for QuotaWaitRegistration {
    fn drop(&mut self) {
        let removed = self
            .capacity
            .shared
            .lock()
            .quota_waiting
            .remove(&self.run_id)
            .is_some();
        if removed {
            self.capacity
                .shared
                .quota_waiting_changed
                .send_modify(|count| *count += 1);
            announce(WaitReport {
                run_id: &self.run_id,
                bus: &self.bus,
            });
        }
    }
}

/// Announces a wait on the bus: the registry is updated first, the event goes out after the
/// lock is released, and the end of the wait (a slot, a cancellation) is announced the same way.
struct WaitRegistration<'a> {
    capacity: &'a ProviderCapacity,
    report: WaitReport<'a>,
}

impl<'a> WaitRegistration<'a> {
    fn begin(capacity: &'a ProviderCapacity, report: WaitReport<'a>) -> Self {
        *capacity
            .shared
            .lock()
            .waiting
            .entry(report.run_id.to_owned())
            .or_default() += 1;
        announce(report);
        Self { capacity, report }
    }
}

impl Drop for WaitRegistration<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.capacity.shared.lock();
            if let Some(count) = state.waiting.get_mut(self.report.run_id) {
                *count -= 1;
                if *count == 0 {
                    state.waiting.remove(self.report.run_id);
                }
            }
        }
        announce(self.report);
    }
}

/// Re-announces the run's activity so a client reads its summary again.
fn announce(report: WaitReport<'_>) {
    report.bus.emit(Event::new(LifecycleEvent::RunProgress {
        run_id: report.run_id.to_owned(),
        activity: RunActivity::Model,
        compaction_operation_id: None,
        context: None,
    }));
}

/// Takes a slot of the profile around every inference call of the client it wraps. The
/// other methods, including the optional capabilities' presence, are the inner client's own.
pub(crate) struct CapacityClient {
    inner: Arc<dyn ProviderClient>,
    profile: String,
    capacity: ProviderCapacity,
    search: Option<CapacitySearch>,
    images: Option<CapacityImages>,
    compaction: Option<CapacityCompaction>,
}

impl CapacityClient {
    pub(crate) fn new(
        inner: Arc<dyn ProviderClient>,
        profile: &str,
        capacity: ProviderCapacity,
    ) -> Self {
        let slot = |capacity: &ProviderCapacity| Slot {
            inner: Arc::clone(&inner),
            profile: profile.to_owned(),
            capacity: capacity.clone(),
        };
        Self {
            search: inner.hosted_web_search().map(|search| CapacitySearch {
                name: search.provider_name(),
                slot: slot(&capacity),
            }),
            images: inner.image_generation().map(|images| CapacityImages {
                name: images.provider_name(),
                slot: slot(&capacity),
            }),
            compaction: inner.compactor().map(|_| CapacityCompaction {
                slot: slot(&capacity),
            }),
            inner,
            profile: profile.to_owned(),
            capacity,
        }
    }

    /// The client this one wraps, for a call whose slot is already held.
    pub(crate) fn inner(&self) -> &Arc<dyn ProviderClient> {
        &self.inner
    }

    async fn slot(&self, request: &ChatRequest, bus: Option<&EventBus>) -> CapacityGuard {
        let report = request
            .observation
            .as_ref()
            .filter(|observation| observation.purpose == RequestPurpose::Agent)
            .zip(bus)
            .map(|(observation, bus)| WaitReport {
                run_id: &observation.run_id,
                bus,
            });
        self.capacity.acquire(&self.profile, report).await
    }
}

/// The parts the optional capabilities need to take a slot of their own.
struct Slot {
    inner: Arc<dyn ProviderClient>,
    profile: String,
    capacity: ProviderCapacity,
}

impl Slot {
    async fn take(&self) -> CapacityGuard {
        self.capacity.acquire(&self.profile, None).await
    }
}

struct CapacitySearch {
    name: &'static str,
    slot: Slot,
}

#[async_trait]
impl HostedWebSearch for CapacitySearch {
    fn provider_name(&self) -> &'static str {
        self.name
    }

    async fn search(
        &self,
        auth: &ProviderAuth,
        request: &HostedWebSearchRequest,
    ) -> Result<HostedWebSearchResponse, HostedWebSearchError> {
        let _slot = self.slot.take().await;
        match self.slot.inner.hosted_web_search() {
            Some(inner) => inner.search(auth, request).await,
            None => Err(HostedWebSearchError::Unsupported),
        }
    }
}

struct CapacityImages {
    name: &'static str,
    slot: Slot,
}

#[async_trait]
impl ImageGeneration for CapacityImages {
    fn provider_name(&self) -> &'static str {
        self.name
    }

    async fn generate(
        &self,
        auth: &ProviderAuth,
        request: &ImageGenerationRequest,
    ) -> Result<ImageGenerationResponse, ImageGenerationError> {
        let _slot = self.slot.take().await;
        match self.slot.inner.image_generation() {
            Some(inner) => inner.generate(auth, request).await,
            None => Err(ImageGenerationError::Rejected(
                "image generation is unavailable".into(),
            )),
        }
    }
}

struct CapacityCompaction {
    slot: Slot,
}

#[async_trait]
impl Compactor for CapacityCompaction {
    async fn compact(&self, request: &ChatRequest) -> Result<CompactionResult, ProviderError> {
        let _slot = self.slot.take().await;
        match self.slot.inner.compactor() {
            Some(inner) => inner.compact(request).await,
            None => Err(ProviderError::Request(
                "official compaction is unavailable".into(),
            )),
        }
    }
}

/// A stream that keeps its slot until it ends, fails or is dropped.
struct HeldStream {
    inner: DeltaStream,
    slot: Option<CapacityGuard>,
}

impl Stream for HeldStream {
    type Item = Result<StreamEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let polled = self.inner.as_mut().poll_next(cx);
        if let Poll::Ready(item) = &polled
            && matches!(
                item,
                None | Some(Err(_) | Ok(StreamEvent::Completed { .. }))
            )
        {
            self.slot = None;
        }
        polled
    }
}

#[async_trait]
impl ProviderClient for CapacityClient {
    async fn resolve_responses_scope(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<Option<providers::ResolvedResponsesScope>, ProviderError> {
        self.inner.resolve_responses_scope(auth, request).await
    }

    async fn attribute_refusal(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<Option<String>, ProviderError> {
        self.inner.attribute_refusal(auth, request).await
    }

    fn generation_refusal(&self, request: &ChatRequest) -> Option<String> {
        self.inner.generation_refusal(request)
    }

    fn setup_readiness(&self) -> Result<(), providers::SetupProblem> {
        self.inner.setup_readiness()
    }

    fn unavailable_reason(&self) -> Option<String> {
        self.inner.unavailable_reason()
    }

    async fn list_models(&self, auth: &ProviderAuth) -> Result<Option<Vec<String>>, ProviderError> {
        self.inner.list_models(auth).await
    }

    async fn list_model_catalog(
        &self,
        auth: &ProviderAuth,
    ) -> Result<Option<Vec<CodexModelInfo>>, ProviderError> {
        self.inner.list_model_catalog(auth).await
    }

    fn hosted_web_search(&self) -> Option<&dyn HostedWebSearch> {
        self.search
            .as_ref()
            .map(|search| search as &dyn HostedWebSearch)
    }

    fn image_generation(&self) -> Option<&dyn ImageGeneration> {
        self.images
            .as_ref()
            .map(|images| images as &dyn ImageGeneration)
    }

    fn compactor(&self) -> Option<&dyn Compactor> {
        self.compaction
            .as_ref()
            .map(|compaction| compaction as &dyn Compactor)
    }

    fn summary_boundary_host(&self) -> Option<&dyn providers::SummaryBoundaryHost> {
        self.inner.summary_boundary_host()
    }

    fn replays_compaction(&self) -> bool {
        self.inner.replays_compaction()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }

    fn supports_structured_output(&self) -> bool {
        self.inner.supports_structured_output()
    }

    async fn supports_tool_choice_none(&self, request: &ChatRequest) -> bool {
        self.inner.supports_tool_choice_none(request).await
    }

    fn answers_side_questions_by_fork(&self) -> bool {
        self.inner.answers_side_questions_by_fork()
    }

    async fn answer_side_question(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
        side: SideQuestion,
    ) -> Result<ChatResponse, ProviderError> {
        let _slot = self.slot(request, None).await;
        self.inner.answer_side_question(auth, request, side).await
    }

    fn retry_policy(&self) -> providers::RetryPolicy {
        self.inner.retry_policy()
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        let _slot = self.slot(request, None).await;
        self.inner.send(auth, request).await
    }

    async fn stream(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        let slot = self.slot(request, None).await;
        let inner = self.inner.stream(auth, request).await?;
        Ok(Box::pin(HeldStream {
            inner,
            slot: Some(slot),
        }))
    }

    async fn send_streaming(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
        bus: &EventBus,
    ) -> Result<ChatResponse, ProviderError> {
        let _slot = self.slot(request, Some(bus)).await;
        self.inner.send_streaming(auth, request, bus).await
    }
}

#[cfg(test)]
mod fifo_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(entries: &[(&str, Option<u32>)]) -> BTreeMap<String, Option<NonZeroU32>> {
        entries
            .iter()
            .map(|(name, limit)| ((*name).to_owned(), limit.and_then(NonZeroU32::new)))
            .collect()
    }

    fn capacity(entries: &[(&str, Option<u32>)]) -> ProviderCapacity {
        let capacity = ProviderCapacity::new();
        capacity.apply_limits(&limits(entries));
        capacity
    }

    #[test]
    fn the_last_slot_goes_to_exactly_one_taker() {
        let capacity = capacity(&[("a", Some(1))]);
        let first = capacity.try_acquire("a");
        assert!(first.is_some());
        assert!(capacity.try_acquire("a").is_none());
        assert_eq!(capacity.in_use("a"), 1);
        drop(first);
        assert!(capacity.try_acquire("a").is_some());
    }

    #[test]
    fn a_profile_without_a_limit_never_refuses_but_still_counts() {
        let capacity = capacity(&[("a", None)]);
        let guards: Vec<_> = (0..5).map(|_| capacity.try_acquire("a").unwrap()).collect();
        assert_eq!(capacity.in_use("a"), 5);
        assert!(!capacity.has_limits());
        drop(guards);
        assert_eq!(capacity.in_use("a"), 0);
    }

    #[test]
    fn profiles_do_not_share_slots() {
        let capacity = capacity(&[("a", Some(1)), ("b", Some(1))]);
        let _a = capacity.try_acquire("a").unwrap();
        assert!(capacity.try_acquire("b").is_some());
    }

    #[tokio::test]
    async fn a_waiter_gets_the_slot_the_moment_it_is_returned() {
        let capacity = capacity(&[("a", Some(1))]);
        let held = capacity.try_acquire("a").unwrap();
        let mut waiter = Box::pin(capacity.acquire("a", None));
        assert!(futures_util::poll!(waiter.as_mut()).is_pending());
        drop(held);
        let guard = waiter.await;
        assert_eq!(capacity.in_use("a"), 1);
        drop(guard);
        assert_eq!(capacity.in_use("a"), 0);
    }

    #[tokio::test]
    async fn a_dropped_waiter_leaves_neither_a_slot_nor_a_wait() {
        let capacity = capacity(&[("a", Some(1))]);
        let held = capacity.try_acquire("a").unwrap();
        let bus = EventBus::new(16);
        let report = WaitReport {
            run_id: "run",
            bus: &bus,
        };
        let mut waiter = Box::pin(capacity.acquire("a", Some(report)));
        assert!(futures_util::poll!(waiter.as_mut()).is_pending());
        assert!(capacity.is_waiting("run"));
        drop(waiter);
        assert!(!capacity.is_waiting("run"));
        assert_eq!(capacity.in_use("a"), 1);
        drop(held);
        assert_eq!(capacity.in_use("a"), 0);
    }

    #[tokio::test]
    async fn raising_or_removing_a_limit_wakes_the_waiters() {
        let capacity = capacity(&[("a", Some(1))]);
        let _held = capacity.try_acquire("a").unwrap();
        let mut waiter = Box::pin(capacity.acquire("a", None));
        assert!(futures_util::poll!(waiter.as_mut()).is_pending());
        capacity.apply_limits(&limits(&[("a", Some(2))]));
        let first = waiter.await;
        let mut next = Box::pin(capacity.acquire("a", None));
        assert!(futures_util::poll!(next.as_mut()).is_pending());
        capacity.apply_limits(&limits(&[("a", None)]));
        let second = next.await;
        assert_eq!(capacity.in_use("a"), 3);
        drop((first, second));
    }

    #[test]
    fn a_lowered_limit_cuts_nothing_but_holds_new_slots_back() {
        let capacity = capacity(&[("a", Some(3))]);
        let guards: Vec<_> = (0..3).map(|_| capacity.try_acquire("a").unwrap()).collect();
        capacity.apply_limits(&limits(&[("a", Some(1))]));
        assert_eq!(capacity.in_use("a"), 3);
        let mut guards = guards;
        guards.pop();
        guards.pop();
        assert!(capacity.try_acquire("a").is_none(), "one in use, limit one");
        guards.pop();
        assert!(capacity.try_acquire("a").is_some());
    }

    #[test]
    fn a_removed_and_added_profile_keeps_one_count() {
        let capacity = capacity(&[("a", Some(1))]);
        let held = capacity.try_acquire("a").unwrap();
        capacity.apply_limits(&limits(&[]));
        assert!(
            capacity.try_acquire("a").is_some(),
            "unlimited while absent"
        );
        capacity.apply_limits(&limits(&[("a", Some(1))]));
        assert_eq!(capacity.in_use("a"), 1, "the count was not split");
        assert!(capacity.try_acquire("a").is_none());
        drop(held);
    }

    #[test]
    fn a_reservation_is_used_only_by_its_own_registry_and_profile() {
        let capacity = capacity(&[("a", Some(1)), ("b", Some(1))]);
        let other = ProviderCapacity::new();
        let reservation = ProviderReservation::new(capacity.try_acquire("a").unwrap());
        assert!(reservation.claim(&other, "a").is_none());
        assert_eq!(capacity.in_use("a"), 0, "a refused reservation is freed");
        let reservation = ProviderReservation::new(capacity.try_acquire("a").unwrap());
        assert!(reservation.claim(&capacity, "b").is_none());
        assert_eq!(capacity.in_use("a"), 0);
        let reservation = ProviderReservation::new(capacity.try_acquire("a").unwrap());
        let guard = reservation.claim(&capacity, "a").unwrap();
        assert_eq!(capacity.in_use("a"), 1);
        drop(guard);
        assert_eq!(capacity.in_use("a"), 0);
    }

    fn quota_capacity() -> ProviderCapacity {
        let mut config = config::Config::default();
        config.providers.insert(
            "a".into(),
            config::ProviderProfileConfig {
                stop_at_quota_used_percent: Some(90),
                ..Default::default()
            },
        );
        ProviderCapacity::from_config(&config)
    }

    fn stop(capacity: &ProviderCapacity, reason: Option<&str>) {
        let (version, _) = capacity.applied_stop_profiles();
        let stopped = reason
            .map(|reason| ("a".to_owned(), reason.to_owned()))
            .into_iter()
            .collect();
        assert!(capacity.replace_quota_stops(version, stopped));
    }

    #[tokio::test]
    async fn a_hold_exists_only_while_its_profile_is_stopped_and_ends_when_the_stop_lifts() {
        let capacity = quota_capacity();
        assert!(capacity.quota_hold("a").is_none());
        stop(&capacity, Some("92%"));
        let mut hold = capacity.quota_hold("a").unwrap();
        assert_eq!((hold.profile(), hold.reason()), ("a", "92%"));
        assert!(capacity.quota_hold("b").is_none());
        assert!(futures_util::poll!(Box::pin(hold.changed())).is_pending());
        stop(&capacity, None);
        hold.changed().await;
        assert!(capacity.quota_hold("a").is_none());
    }

    #[tokio::test]
    async fn a_stop_that_lifts_and_returns_with_another_reason_still_wakes_a_hold() {
        let capacity = quota_capacity();
        stop(&capacity, Some("92%"));
        let mut hold = capacity.quota_hold("a").unwrap();
        // The stop lifts and comes back with another reason: the set changed twice since the
        // hold was taken, and the hold learns of it without anything else happening.
        stop(&capacity, None);
        stop(&capacity, Some("95%"));
        hold.changed().await;
    }

    #[tokio::test]
    async fn a_hold_wakes_on_a_changed_stop_set_or_an_applied_configuration() {
        let capacity = quota_capacity();
        stop(&capacity, Some("92%"));
        let mut hold = capacity.quota_hold("a").unwrap();
        stop(&capacity, Some("92%"));
        assert!(
            futures_util::poll!(Box::pin(hold.changed())).is_pending(),
            "the same verdict again changes nothing"
        );
        let (_, applied) = capacity.applied_stop_profiles();
        let mut config = config::Config::default();
        config
            .providers
            .insert("a".into(), applied["a"].as_ref().clone());
        capacity.apply_config(&config);
        hold.changed().await;
        assert!(
            capacity.quota_hold("a").is_some(),
            "an applied configuration wakes the hold to look again, and an unchanged source keeps its stop"
        );
        let mut hold = capacity.quota_hold("a").unwrap();
        config.providers.remove("a");
        capacity.apply_config(&config);
        hold.changed().await;
        assert!(capacity.quota_hold("a").is_none(), "its rule is gone");
    }

    #[test]
    fn a_registration_counts_the_run_until_it_is_dropped_and_says_so_on_the_bus() {
        let capacity = quota_capacity();
        stop(&capacity, Some("92%"));
        let bus = Arc::new(EventBus::new(16));
        let mut events = bus.subscribe();
        let counts = capacity.subscribe_quota_waiting();
        let hold = capacity.quota_hold("a").unwrap();
        let first = hold.register("run-1", Arc::clone(&bus));
        let second = hold.register("run-2", Arc::clone(&bus));
        assert!(capacity.is_quota_waiting("run-1"));
        assert_eq!(
            capacity.quota_waiting(),
            BTreeMap::from([("a".to_owned(), 2)])
        );
        assert!(counts.has_changed().unwrap());
        assert!(
            !capacity.is_waiting("run-1"),
            "a slot wait is another thing"
        );
        drop(first);
        assert!(!capacity.is_quota_waiting("run-1"));
        assert_eq!(
            capacity.quota_waiting(),
            BTreeMap::from([("a".to_owned(), 1)])
        );
        drop(second);
        assert!(capacity.quota_waiting().is_empty());
        let announced = events.drain_pending_snapshot().len();
        assert_eq!(announced, 4, "each start and each end is announced once");
    }

    struct GatedClient {
        started: tokio::sync::mpsc::UnboundedSender<()>,
        release:
            tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Result<(), ProviderError>>>,
    }

    fn gated() -> (
        Arc<GatedClient>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        tokio::sync::mpsc::UnboundedSender<Result<(), ProviderError>>,
    ) {
        let (started, started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release) = tokio::sync::mpsc::unbounded_channel();
        (
            Arc::new(GatedClient {
                started,
                release: tokio::sync::Mutex::new(release),
            }),
            started_rx,
            release_tx,
        )
    }

    pub(super) fn request() -> ChatRequest {
        ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: "m".into(),
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier: None,
            access_program: None,
            output_schema: None,
            tool_choice: None,
            observation: None,
        }
    }

    pub(super) fn response() -> ChatResponse {
        ChatResponse {
            message: providers::Message {
                role: providers::Role::Assistant,
                content: Vec::new(),
            },
            usage: providers::Usage::default(),
            usage_reported: true,
            finish_reason: providers::FinishReason::Stop,
        }
    }

    #[async_trait]
    impl ProviderClient for GatedClient {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                streaming: true,
                tool_use: false,
                reasoning: false,
            }
        }

        async fn send(
            &self,
            _: &ProviderAuth,
            _: &ChatRequest,
        ) -> Result<ChatResponse, ProviderError> {
            self.started.send(()).unwrap();
            let next = self.release.lock().await.recv().await.unwrap();
            next.map(|()| response())
        }

        async fn stream(
            &self,
            _: &ProviderAuth,
            _: &ChatRequest,
        ) -> Result<DeltaStream, ProviderError> {
            self.started.send(()).unwrap();
            Ok(Box::pin(futures_util::stream::unfold((), |()| async {
                Some((
                    Ok(StreamEvent::Completed {
                        response: response(),
                    }),
                    (),
                ))
            })))
        }
    }

    #[tokio::test]
    async fn a_call_holds_its_slot_until_the_response_or_the_failure() {
        let capacity = capacity(&[("a", Some(1))]);
        let (inner, mut started, release) = gated();
        let client = Arc::new(CapacityClient::new(inner, "a", capacity.clone()));
        let auth = ProviderAuth::new("test-key");
        for outcome in [Ok(()), Err(ProviderError::Timeout)] {
            let call = {
                let client = Arc::clone(&client);
                let auth = auth.clone();
                tokio::spawn(async move { client.send(&auth, &request()).await })
            };
            started.recv().await.unwrap();
            assert_eq!(capacity.in_use("a"), 1, "held while in flight");
            assert!(capacity.try_acquire("a").is_none());
            let expected_ok = outcome.is_ok();
            release.send(outcome).unwrap();
            assert_eq!(call.await.unwrap().is_ok(), expected_ok);
            assert_eq!(capacity.in_use("a"), 0, "freed after the call");
        }
    }

    #[tokio::test]
    async fn a_second_call_starts_only_when_the_first_has_ended() {
        let capacity = capacity(&[("a", Some(1))]);
        let (inner, mut started, release) = gated();
        let client = Arc::new(CapacityClient::new(inner, "a", capacity.clone()));
        let auth = ProviderAuth::new("test-key");
        let first = {
            let (client, auth) = (Arc::clone(&client), auth.clone());
            tokio::spawn(async move { client.send(&auth, &request()).await })
        };
        started.recv().await.unwrap();
        // The second call is polled until it is pending on the slot: the registry holds it,
        // and the provider has seen one call only.
        let mut second = Box::pin({
            let client = Arc::clone(&client);
            async move { client.send(&auth, &request()).await }
        });
        assert!(futures_util::poll!(second.as_mut()).is_pending());
        assert!(started.try_recv().is_err());
        release.send(Ok(())).unwrap();
        first.await.unwrap().unwrap();
        let second = tokio::spawn(second);
        started.recv().await.unwrap();
        release.send(Ok(())).unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(capacity.in_use("a"), 0);
    }

    #[tokio::test]
    async fn a_stream_holds_its_slot_until_it_ends_or_is_dropped() {
        use futures_util::StreamExt;

        let capacity = capacity(&[("a", Some(1))]);
        let (inner, _started, _release) = gated();
        let client = CapacityClient::new(inner, "a", capacity.clone());
        let auth = ProviderAuth::new("test-key");

        let mut stream = client.stream(&auth, &request()).await.unwrap();
        assert_eq!(capacity.in_use("a"), 1, "held before any delta");
        let ended = stream.next().await.unwrap().unwrap();
        assert!(matches!(ended, StreamEvent::Completed { .. }));
        assert_eq!(capacity.in_use("a"), 0, "freed at the terminal event");
        drop(stream);

        let stream = client.stream(&auth, &request()).await.unwrap();
        assert_eq!(capacity.in_use("a"), 1);
        drop(stream);
        assert_eq!(capacity.in_use("a"), 0, "freed when dropped");
    }
}
