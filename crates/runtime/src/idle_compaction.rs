//! Idle compaction: summarize a conversation that is waiting for input before its
//! provider prompt cache expires.
//!
//! This module owns the pieces that are shared by the model boundary (which stamps the
//! send time of a request), the runtime (live settings) and the agent loop (the timer):
//! the injectable clocks and the live settings. The delay table and its resolution live in
//! `config`, so the GUI and the runtime cannot disagree about them.
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use tokio::sync::watch;

/// The idle timer never fires sooner than this after the run entered its idle wait.
/// A deadline that would pass inside this window is skipped, not shortened.
pub(crate) const MIN_IDLE_WAIT: Duration = Duration::from_secs(60);

/// Time sources of one idle wait.
///
/// `monotonic` drives the timer; `wall` keeps counting while the machine sleeps, so a
/// timer that was delayed by a suspend can be recognised and refused.
pub trait IdleClock: Send + Sync + 'static {
    /// A reading that never goes backwards (it may stop while the machine sleeps).
    fn monotonic(&self) -> Duration;
    /// A reading that keeps counting across a suspend. It can jump backwards, which
    /// callers treat as "unknown", never as "early".
    fn wall(&self) -> SystemTime;
    /// Resolves once `monotonic()` has reached `at`.
    fn sleep_until(&self, at: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// The clock a run uses unless a test replaces it.
pub(crate) fn system_clock() -> Arc<dyn IdleClock> {
    Arc::new(SystemIdleClock::new())
}

/// The clock of a running process.
#[derive(Debug)]
pub struct SystemIdleClock {
    origin: tokio::time::Instant,
}

impl SystemIdleClock {
    pub(crate) fn new() -> Self {
        Self {
            origin: tokio::time::Instant::now(),
        }
    }
}

impl IdleClock for SystemIdleClock {
    fn monotonic(&self) -> Duration {
        self.origin.elapsed()
    }

    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }

    fn sleep_until(&self, at: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(tokio::time::sleep_until(self.origin + at))
    }
}

/// A clock that only moves when a test says so. Nothing sleeps for real.
#[doc(hidden)]
#[derive(Debug)]
pub struct ManualIdleClock {
    state: Mutex<(Duration, SystemTime)>,
    monotonic: watch::Sender<Duration>,
    sleepers: Arc<AtomicUsize>,
    sleeper_changes: watch::Sender<usize>,
}

impl ManualIdleClock {
    /// A clock at an arbitrary fixed origin.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((
                Duration::ZERO,
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            )),
            monotonic: watch::channel(Duration::ZERO).0,
            sleepers: Arc::new(AtomicUsize::new(0)),
            sleeper_changes: watch::channel(0).0,
        })
    }

    /// Moves both readings forward, like time passing while the machine is awake.
    pub fn advance(&self, by: Duration) {
        self.advance_split(by, by);
    }

    /// Moves only the suspend-inclusive reading, like the machine sleeping.
    pub fn advance_wall_only(&self, by: Duration) {
        self.advance_split(Duration::ZERO, by);
    }

    /// Moves the readings independently.
    pub fn advance_split(&self, monotonic: Duration, wall: Duration) {
        let now = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.0 += monotonic;
            state.1 += wall;
            state.0
        };
        self.monotonic.send_replace(now);
    }

    /// Moves the suspend-inclusive reading backwards.
    pub fn rewind_wall(&self, by: Duration) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.1 -= by;
    }

    /// The number of timers currently waiting on this clock.
    pub fn sleepers(&self) -> usize {
        self.sleepers.load(Ordering::SeqCst)
    }

    /// Resolves once at least `count` timers are waiting.
    pub async fn wait_for_sleepers(&self, count: usize) {
        let mut changes = self.sleeper_changes.subscribe();
        while self.sleepers() < count {
            if changes.changed().await.is_err() {
                return;
            }
        }
    }
}

struct SleeperGuard {
    sleepers: Arc<AtomicUsize>,
    changes: watch::Sender<usize>,
}

impl SleeperGuard {
    fn register(clock: &ManualIdleClock) -> Self {
        let now = clock.sleepers.fetch_add(1, Ordering::SeqCst) + 1;
        clock.sleeper_changes.send_replace(now);
        Self {
            sleepers: Arc::clone(&clock.sleepers),
            changes: clock.sleeper_changes.clone(),
        }
    }
}

impl Drop for SleeperGuard {
    fn drop(&mut self) {
        let now = self.sleepers.fetch_sub(1, Ordering::SeqCst) - 1;
        self.changes.send_replace(now);
    }
}

impl IdleClock for ManualIdleClock {
    fn monotonic(&self) -> Duration {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
    }

    fn wall(&self) -> SystemTime {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
    }

    fn sleep_until(&self, at: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let mut changes = self.monotonic.subscribe();
        let guard = SleeperGuard::register(self);
        Box::pin(async move {
            let _guard = guard;
            while *changes.borrow_and_update() < at {
                if changes.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        })
    }
}

/// When one request was handed to the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdleStamp {
    pub(crate) monotonic: Duration,
    pub(crate) wall: SystemTime,
}

impl IdleStamp {
    pub(crate) fn take(clock: &dyn IdleClock) -> Self {
        Self {
            monotonic: clock.monotonic(),
            wall: clock.wall(),
        }
    }
}

/// The route a request was actually sent through. Never inferred from a role or entry.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IdleOrigin {
    pub(crate) profile: String,
    pub(crate) model_id: String,
    /// Speed and Daybreak of the member that sent.
    pub(crate) attributes: config::ModelAttributes,
    /// Where the request went. `None` names no connection, so nothing is sent again.
    pub(crate) connection: Option<IdleConnection>,
    /// The request went to the resident Claude Agent SDK backend. Its idle compaction is the
    /// host's own summary and a new session (6b-I), never a model request.
    pub(crate) resident_sdk: bool,
}

/// What a profile connects to and with which credential. Two requests share a prompt
/// cache only when this is equal, so an idle summary is sent only while the profile still
/// resolves to the connection the frozen request used. The credential is held to be
/// compared, never printed.
#[derive(Clone, PartialEq)]
pub struct IdleConnection {
    provider_type: model::ProviderType,
    api_protocol: model::ApiProtocol,
    base_url: String,
    credential: routing::CredentialRef,
    auth: providers::ProviderAuth,
}

impl IdleConnection {
    pub(crate) fn of(provider: &routing::ComposedProvider) -> Self {
        Self {
            provider_type: provider.profile.provider_type,
            api_protocol: provider.profile.api_protocol,
            base_url: provider.profile.base_url.clone(),
            credential: provider.profile.credential.clone(),
            auth: provider.auth.clone(),
        }
    }
}

impl std::fmt::Debug for IdleConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IdleConnection")
            .field("provider_type", &self.provider_type)
            .field("api_protocol", &self.api_protocol)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

/// Whether a thread is archived, as the host's sidebar says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadArchive {
    /// The thread exists, its state was resolved and it is not archived.
    Active,
    Archived,
    /// Missing, deleted, unresolvable or unreadable. Never treated as active.
    Unknown,
}

/// The host's answer to "is this thread archived?" and its notice that the answer may
/// have changed. The runtime depends on this narrow port only; the host owns the sidebar.
pub trait ThreadArchiveAuthority: Send + Sync + 'static {
    /// The effective archive state (family inheritance and lane closes included).
    fn state(&self, thread_id: &str) -> ThreadArchive;
    /// Ticks after any saved change that may have altered an archive state. A tick does
    /// not say which thread changed: waiters read their own state again.
    fn changes(&self) -> watch::Receiver<u64>;
}

/// An authority a test drives by hand.
#[doc(hidden)]
#[derive(Debug)]
pub struct ManualArchive {
    states: Mutex<BTreeMap<String, ThreadArchive>>,
    changes: watch::Sender<u64>,
}

impl ManualArchive {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            states: Mutex::new(BTreeMap::new()),
            changes: watch::channel(0).0,
        })
    }

    /// Sets a thread's state and ticks `changes`.
    pub fn set(&self, thread_id: &str, state: ThreadArchive) {
        self.states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(thread_id.to_owned(), state);
        self.changes.send_modify(|tick| *tick += 1);
    }

    /// Sets a thread's state without announcing it, like a change another process saved.
    pub fn set_silently(&self, thread_id: &str, state: ThreadArchive) {
        self.states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(thread_id.to_owned(), state);
    }
}

impl ThreadArchiveAuthority for ManualArchive {
    fn state(&self, thread_id: &str) -> ThreadArchive {
        self.states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(thread_id)
            .copied()
            .unwrap_or(ThreadArchive::Unknown)
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
}

const FENCE_PREPARING: u8 = 0;
const FENCE_CANCELLED: u8 = 1;
const FENCE_COMMITTING: u8 = 2;

/// Decides, once, whether one idle compaction replaces the history or an input wins.
///
/// An input that arrives while the summary is being prepared moves `Preparing` to
/// `Cancelled`; the commit moves it to `Committing` right before the last durable step.
/// Whichever happens first is final. Neither transition waits or does I/O.
pub(crate) struct IdleFence {
    state: std::sync::atomic::AtomicU8,
    cancelled: watch::Sender<bool>,
    #[cfg(any(test, feature = "idle-test-support"))]
    hooks: Mutex<CommitHooks>,
}

/// Test stops at the two sides of the fence decision, run on the committing thread.
#[cfg(any(test, feature = "idle-test-support"))]
#[derive(Default)]
pub struct CommitHooks {
    /// Runs right before the commit tries to take the fence.
    pub before: Option<Box<dyn FnOnce() + Send>>,
    /// Runs right after the commit took the fence, before the final COMMIT.
    pub after: Option<Box<dyn FnOnce() + Send>>,
}

impl IdleFence {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::atomic::AtomicU8::new(FENCE_PREPARING),
            cancelled: watch::channel(false).0,
            #[cfg(any(test, feature = "idle-test-support"))]
            hooks: Mutex::new(CommitHooks::default()),
        })
    }

    /// An input won. `false` when the commit already started: the input then simply
    /// follows the new history.
    pub(crate) fn cancel(&self) -> bool {
        match self.state.compare_exchange(
            FENCE_PREPARING,
            FENCE_CANCELLED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => {
                self.cancelled.send_replace(true);
                true
            }
            Err(previous) => previous == FENCE_CANCELLED,
        }
    }

    /// The commit won (or already holds the fence).
    pub(crate) fn begin_commit(&self) -> bool {
        match self.state.compare_exchange(
            FENCE_PREPARING,
            FENCE_COMMITTING,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => true,
            Err(previous) => previous == FENCE_COMMITTING,
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::SeqCst) == FENCE_CANCELLED
    }

    /// Resolves once an input won.
    pub(crate) async fn cancelled(&self) {
        let mut cancelled = self.cancelled.subscribe();
        let _ = cancelled.wait_for(|cancelled| *cancelled).await;
    }

    /// Lets a test hold the commit on either side of the fence decision.
    #[cfg(any(test, feature = "idle-test-support"))]
    pub(crate) fn set_hooks(&self, hooks: CommitHooks) {
        *self
            .hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hooks;
    }
}

impl storage::thread_index::SnapshotCommitGate for IdleFence {
    fn permit_commit(&self) -> bool {
        #[cfg(any(test, feature = "idle-test-support"))]
        {
            let before = self
                .hooks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .before
                .take();
            if let Some(hook) = before {
                hook();
            }
        }
        let permitted = self.begin_commit();
        #[cfg(any(test, feature = "idle-test-support"))]
        if permitted {
            let after = self
                .hooks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .after
                .take();
            if let Some(hook) = after {
                hook();
            }
        }
        permitted
    }
}

/// Live settings of the idle timer.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct IdleSettings {
    pub(crate) idle: config::IdleCompactionConfig,
    /// `compaction.enabled` of the same configuration.
    pub(crate) compaction_enabled: bool,
    /// Provider type of each configured profile, for the per-type default delay.
    pub(crate) provider_types: BTreeMap<String, config::ProviderTypeConfig>,
}

impl IdleSettings {
    pub(crate) fn from_config(config: &config::Config) -> Self {
        Self {
            idle: config.compaction.idle.clone(),
            compaction_enabled: config.compaction.enabled,
            provider_types: config
                .providers
                .iter()
                .map(|(name, profile)| (name.clone(), profile.provider_type))
                .collect(),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.idle.enabled && self.compaction_enabled
    }

    /// Effective delay of the route a request was sent through, or `None` for Off.
    pub(crate) fn delay_minutes(&self, origin: &IdleOrigin) -> Option<u32> {
        if !self.enabled() {
            return None;
        }
        self.idle.effective_delay_minutes(
            &origin.profile,
            self.provider_types.get(&origin.profile).copied(),
            &origin.model_id,
        )
    }
}

/// Runtime-wide state of the feature: the clock and the settings every waiting loop
/// observes. Updating the settings wakes the waits that are already running.
pub(crate) struct IdleShared {
    clock: OnceLock<Arc<dyn IdleClock>>,
    settings: watch::Sender<Arc<IdleSettings>>,
    decisions: watch::Sender<u64>,
    archive: OnceLock<Arc<dyn ThreadArchiveAuthority>>,
    #[cfg(any(test, feature = "idle-test-support"))]
    commit_hooks: Mutex<Option<CommitHooks>>,
}

impl Default for IdleShared {
    fn default() -> Self {
        Self {
            clock: OnceLock::new(),
            settings: watch::channel(Arc::new(IdleSettings::default())).0,
            decisions: watch::channel(0).0,
            archive: OnceLock::new(),
            #[cfg(any(test, feature = "idle-test-support"))]
            commit_hooks: Mutex::new(None),
        }
    }
}

impl IdleShared {
    /// The fence of an idle compaction that is about to start, with the test stops armed
    /// for it.
    pub(crate) fn new_fence(&self) -> Arc<IdleFence> {
        let fence = IdleFence::new();
        #[cfg(any(test, feature = "idle-test-support"))]
        if let Some(hooks) = self
            .commit_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            fence.set_hooks(hooks);
        }
        fence
    }

    pub(crate) fn archive(&self) -> Option<Arc<dyn ThreadArchiveAuthority>> {
        self.archive.get().cloned()
    }

    /// A wait for input just decided whether to reserve a deadline.
    pub(crate) fn note_decision(&self) {
        self.decisions.send_modify(|count| *count += 1);
    }

    pub(crate) fn clock(&self) -> Arc<dyn IdleClock> {
        Arc::clone(self.clock.get_or_init(system_clock))
    }

    pub(crate) fn settings(&self) -> watch::Receiver<Arc<IdleSettings>> {
        self.settings.subscribe()
    }

    fn publish(&self, settings: IdleSettings) {
        self.settings.send_if_modified(|current| {
            if **current == settings {
                return false;
            }
            *current = Arc::new(settings);
            true
        });
    }
}

impl crate::AgentRuntime {
    /// Replaces the clock the idle timer uses. For tests only; the first call wins
    /// and must come before any run starts.
    #[doc(hidden)]
    pub fn with_idle_clock(self, clock: Arc<dyn IdleClock>) -> Self {
        let _ = self.shared.idle_compaction.clock.set(clock);
        self
    }

    /// Arms test stops for the next idle compaction's commit.
    #[doc(hidden)]
    #[cfg(any(test, feature = "idle-test-support"))]
    pub fn hold_next_idle_commit(&self, hooks: CommitHooks) {
        *self
            .shared
            .idle_compaction
            .commit_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hooks);
    }

    /// Installs the host's archive authority. Without one no idle compaction starts,
    /// because a thread that is not known to be active is never summarized. The first
    /// call wins.
    pub fn set_thread_archive_authority(&self, authority: Arc<dyn ThreadArchiveAuthority>) {
        let _ = self.shared.idle_compaction.archive.set(authority);
    }

    /// Applies `[compaction.idle]` and the profiles it names. Waits that are already
    /// running re-evaluate their reservation at once; the loops' captured compaction
    /// policy and sent prefix are not touched.
    pub fn set_idle_compaction(&self, config: &config::Config) {
        self.shared
            .idle_compaction
            .publish(IdleSettings::from_config(config));
    }

    /// The `[compaction.idle]` settings the running core follows now.
    pub fn idle_compaction_settings(&self) -> config::IdleCompactionConfig {
        let settings = self.shared.idle_compaction.settings();
        let settings = settings.borrow();
        settings.idle.clone()
    }

    pub(crate) fn idle_clock(&self) -> Arc<dyn IdleClock> {
        self.shared.idle_compaction.clock()
    }

    /// Counts the idle waits that have decided whether to reserve a deadline, so a test
    /// can tell "no deadline" from "not decided yet".
    #[doc(hidden)]
    pub fn idle_decisions(&self) -> watch::Receiver<u64> {
        self.shared.idle_compaction.decisions.subscribe()
    }
}

#[cfg(test)]
mod tests;
