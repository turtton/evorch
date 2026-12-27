//! The slots of the pool: who owns each lease, which incarnation may connect and what is
//! still unsettled.
//!
//! A lease is owned by one entry of one slot from its admission on, and the entry is taken
//! out exactly once, under the pool's lock. Tasks hold a [`Ticket`] to the entry, so
//! dropping or aborting a task drops no lease. Leases are dropped and observers called
//! after the lock is released.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use cloud::{CloudProvider, EnvironmentId};
use tokio::runtime::Handle;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::connect::{Connection, connect};
use crate::faults::{CALL_EXEC_LIMIT, STOP_PROOF_DEADLINE};
use crate::install::install;
use crate::protocol::{Listed, MAX_REFUSAL_DETAIL, State, StateSummary, Welcome, is_call_id};

use super::conn::{Home, Session};
use super::outcome::{DeathCause, NotSent};
use super::seam::{
    AdoptRejectReason, AdoptRejected, CallLease, CloseReason, CloseReport, CloudTarget, Handoff,
    HandoffReason, Incarnation, PoolConfig, PoolObserver, SessionKey, UnconfirmedCall,
    UnconfirmedCause,
};
use super::{Hooks, ProbeEvent, lock, settle};

/// How long after the call frame was written the executor can still hold the call: its
/// execution limit and then the deadline of the stop proof. Never extended.
pub(super) const CALL_HORIZON: std::time::Duration =
    CALL_EXEC_LIMIT.saturating_add(STOP_PROOF_DEADLINE);

/// The one owner of the core's sessions with executors.
pub struct SessionPool {
    pub(super) runtime: Handle,
    pub(super) config: PoolConfig,
    pub(super) observer: Arc<dyn PoolObserver>,
    state: Mutex<PoolState>,
    /// For those who wait for a lease and have no slot yet.
    pub(super) shutdown: watch::Sender<bool>,
    pub(super) hooks: Hooks,
    weak: Weak<SessionPool>,
}

#[derive(Default)]
pub(super) struct PoolState {
    slots: HashMap<EnvironmentId, EnvSlot>,
    /// Numbers epochs, connection attempts, entries and sessions.
    last: u64,
}

#[derive(Default)]
struct EnvSlot {
    /// The newest incarnation that was closed; it and older ones are refused.
    closed_through: Option<Incarnation>,
    live: Option<SlotInst>,
}

pub(super) struct SlotInst {
    pub incarnation: Incarnation,
    pub epoch: u64,
    retired: watch::Sender<Option<CloseReason>>,
    /// The right to have a call frame with an executor.
    permit: Arc<Semaphore>,
    pub link: Link,
    installed: bool,
    /// Sessions that died here.
    death_gen: u64,
    /// The `death_gen` for which a connection was last started.
    auto_connect_for: Option<u64>,
    pub entries: BTreeMap<u64, Entry>,
    pub watcher: Option<AbortHandle>,
    pub wake: Arc<Notify>,
}

pub(super) enum Link {
    None,
    Connecting {
        attempt: u64,
        task: AbortHandle,
        done: watch::Receiver<Option<Connected>>,
    },
    Live(Arc<Session>),
}

type Connected = Result<Arc<Session>, ConnectFailure>;

#[derive(Debug, Clone)]
pub(super) enum ConnectFailure {
    Install(String),
    Connect(String),
}

pub(super) struct Entry {
    pub lease: Box<dyn CallLease>,
    pub provider: Arc<dyn CloudProvider>,
    pub kind: Kind,
}

pub(super) enum Kind {
    Control,
    Call { info: CallInfo, stage: Stage },
}

#[derive(Debug, Clone)]
pub(super) struct CallInfo {
    pub record_id: String,
    pub run_id: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
    pub tool: String,
}

impl CallInfo {
    fn unconfirmed(
        &self,
        cause: UnconfirmedCause,
        last_observed: Option<StateSummary>,
    ) -> UnconfirmedCall {
        UnconfirmedCall {
            record_id: self.record_id.clone(),
            run_id: self.run_id.clone(),
            call_id: self.call_id.clone(),
            parent_call_id: self.parent_call_id.clone(),
            tool: self.tool.clone(),
            cause,
            last_observed,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Stage {
    /// Not a byte of the call is written.
    Waiting,
    Sent {
        deadline: Instant,
    },
    Unconfirmed {
        cause: UnconfirmedCause,
        observed: Option<StateSummary>,
        deadline: Instant,
    },
}

impl Entry {
    /// What a call that may have run is reported as; `None` for one that cannot have run
    /// and for a control.
    fn unconfirmed(&self) -> Option<UnconfirmedCall> {
        match &self.kind {
            Kind::Control
            | Kind::Call {
                stage: Stage::Waiting,
                ..
            } => None,
            Kind::Call {
                info,
                stage: Stage::Sent { .. },
            } => Some(info.unconfirmed(UnconfirmedCause::InFlight, None)),
            Kind::Call {
                info,
                stage:
                    Stage::Unconfirmed {
                        cause, observed, ..
                    },
            } => Some(info.unconfirmed(*cause, *observed)),
        }
    }
}

/// The calls and leases that go to the observer together.
#[derive(Default)]
pub(super) struct HandoffBatch {
    calls: Vec<UnconfirmedCall>,
    leases: Vec<Box<dyn CallLease>>,
}

impl HandoffBatch {
    /// Takes over an entry taken out of its slot. One that cannot have run has its lease
    /// dropped, so call this outside the pool's lock.
    pub(super) fn push(&mut self, entry: Entry) {
        if let Some(call) = entry.unconfirmed() {
            self.calls.push(call);
            self.leases.push(entry.lease);
        }
    }

    /// Calls the observer; not under the pool's lock.
    pub(super) fn send(self, pool: &SessionPool, env: &EnvironmentId, reason: HandoffReason) {
        let Some(incarnation) = self.leases.first().map(|lease| lease.key().incarnation) else {
            return;
        };
        pool.observer.handoff(Handoff {
            key: SessionKey {
                env: env.clone(),
                incarnation,
            },
            reason,
            calls: self.calls,
            leases: self.leases,
        });
    }
}

/// What is left to do, outside the lock, after an entry was taken out.
#[must_use]
pub(super) struct Removed {
    pub entry: Option<Entry>,
    /// An attempt that no lease is left for.
    connect: Option<AbortHandle>,
}

impl Removed {
    pub(super) fn finish(self, pool: &SessionPool) -> Option<Entry> {
        if let Some(connect) = self.connect {
            connect.abort();
            pool.hooks.emit(ProbeEvent::ConnectInvalidated);
        }
        self.entry
    }
}

impl SlotInst {
    /// The only way an entry leaves a slot that stays.
    pub(super) fn remove(&mut self, entry: u64) -> Removed {
        let entry = self.entries.remove(&entry);
        // A provider handle is not a lease: without one nothing may go on connecting.
        let connect = match &self.link {
            Link::Connecting { task, .. } if self.entries.is_empty() => {
                let task = task.clone();
                self.link = Link::None;
                Some(task)
            }
            _ => None,
        };
        Removed { entry, connect }
    }

    /// The live session died.
    fn ended(&mut self) {
        self.link = Link::None;
        self.death_gen += 1;
    }
}

/// A slot that was taken out of the pool.
struct Retirement {
    connect: Option<AbortHandle>,
    watcher: Option<AbortHandle>,
    session: Option<Arc<Session>>,
    entries: Vec<Entry>,
}

impl Retirement {
    /// Under the pool's lock: whoever waits in the slot hears of it.
    fn new(inst: SlotInst, reason: CloseReason) -> Self {
        inst.retired.send_replace(Some(reason));
        inst.permit.close();
        let (connect, session) = match inst.link {
            Link::None => (None, None),
            Link::Connecting { task, .. } => (Some(task), None),
            Link::Live(session) => (None, Some(session)),
        };
        Self {
            connect,
            watcher: inst.watcher,
            session,
            entries: inst.entries.into_values().collect(),
        }
    }

    /// Outside the lock.
    fn stop(self) -> Vec<Entry> {
        for task in [self.connect, self.watcher].into_iter().flatten() {
            task.abort();
        }
        if let Some(session) = self.session {
            session.kill();
        }
        self.entries
    }
}

impl PoolState {
    fn next(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// The slot of `env`, if it is still the one of `epoch`.
    pub(super) fn inst(&mut self, env: &EnvironmentId, epoch: u64) -> Option<&mut SlotInst> {
        self.slots
            .get_mut(env)?
            .live
            .as_mut()
            .filter(|inst| inst.epoch == epoch)
    }
}

/// A task's claim on an entry. It owns nothing.
#[derive(Debug, Clone)]
pub(super) struct Ticket {
    pub env: EnvironmentId,
    pub epoch: u64,
    pub entry: u64,
}

pub(super) struct Admission {
    pub ticket: Ticket,
    /// Taken under the same lock as the admission: a retirement cannot be missed.
    pub retired: watch::Receiver<Option<CloseReason>>,
    pub permit: Arc<Semaphore>,
}

/// Resolves once the slot is retired.
pub(super) async fn retirement(retired: &mut watch::Receiver<Option<CloseReason>>) -> CloseReason {
    retired
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|reason| *reason)
        .unwrap_or(CloseReason::Closed)
}

pub(super) fn retired_reason(retired: &watch::Receiver<Option<CloseReason>>) -> CloseReason {
    retired.borrow().unwrap_or(CloseReason::Closed)
}

/// What a call that was never written reports when its slot is gone.
pub(super) fn not_sent_after(reason: CloseReason) -> NotSent {
    match reason {
        CloseReason::Replaced => NotSent::Retired,
        CloseReason::Closed | CloseReason::Shutdown => NotSent::Closed,
    }
}

/// Which operation asks for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    /// A new call or control: it may connect.
    Explicit,
    /// Recovery and the watcher: at most one connection per death.
    Auto,
}

#[derive(Debug)]
pub(super) enum SessionError {
    Retired,
    NoAutoReconnect,
    Connect(ConnectFailure),
}

/// The error and its causes, bounded: a refusal quotes the executor.
fn describe(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text.truncate(text.floor_char_boundary(MAX_REFUSAL_DETAIL));
    text
}

impl SessionPool {
    /// Must be called inside a runtime. Starts no task.
    ///
    /// # Panics
    /// Outside a runtime.
    #[must_use]
    pub fn new(config: PoolConfig, observer: Arc<dyn PoolObserver>) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            runtime: Handle::current(),
            config,
            observer,
            state: Mutex::default(),
            shutdown: watch::channel(false).0,
            hooks: Hooks::default(),
            weak: weak.clone(),
        })
    }

    /// What a test observes and holds.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn probe(&self) -> &crate::testing::PoolProbe {
        &self.hooks
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, PoolState> {
        lock(&self.state)
    }

    /// Puts a lease into the slot of its key, replacing an older incarnation. A refused
    /// lease is given back.
    pub(super) fn admit(
        &self,
        lease: Box<dyn CallLease>,
        kind: Kind,
    ) -> Result<Admission, (NotSent, Box<dyn CallLease>)> {
        let key = lease.key().clone();
        let provider = lease.provider();
        let (admission, replaced) = {
            let mut state = self.lock();
            // Read under the lock: `shutdown` closes every slot after setting it.
            if *self.shutdown.borrow() {
                return Err((NotSent::Shutdown, lease));
            }
            let (epoch, entry) = (state.next(), state.next());
            let slot = state.slots.entry(key.env.clone()).or_default();
            if slot.closed_through >= Some(key.incarnation) {
                return Err((NotSent::Closed, lease));
            }
            if slot
                .live
                .as_ref()
                .is_some_and(|inst| inst.incarnation > key.incarnation)
            {
                return Err((NotSent::StaleIncarnation, lease));
            }
            let replaced = slot
                .live
                .take_if(|inst| inst.incarnation < key.incarnation)
                .map(|inst| Retirement::new(inst, CloseReason::Replaced));
            let inst = slot.live.get_or_insert_with(|| SlotInst {
                incarnation: key.incarnation,
                epoch,
                retired: watch::channel(None).0,
                permit: Arc::new(Semaphore::new(1)),
                link: Link::None,
                installed: false,
                death_gen: 0,
                auto_connect_for: None,
                entries: BTreeMap::new(),
                watcher: None,
                wake: Arc::new(Notify::new()),
            });
            inst.entries.insert(
                entry,
                Entry {
                    lease,
                    provider,
                    kind,
                },
            );
            let admission = Admission {
                ticket: Ticket {
                    env: key.env.clone(),
                    epoch: inst.epoch,
                    entry,
                },
                retired: inst.retired.subscribe(),
                permit: Arc::clone(&inst.permit),
            };
            (admission, replaced)
        };
        if let Some(replaced) = replaced {
            let mut batch = HandoffBatch::default();
            for entry in replaced.stop() {
                batch.push(entry);
            }
            batch.send(self, &key.env, HandoffReason::Replaced);
        }
        self.hooks.emit(ProbeEvent::Admitted);
        Ok(admission)
    }

    /// Takes a lease for one operation, unless it is given up first.
    pub(super) async fn lease(
        &self,
        target: &CloudTarget,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Box<dyn CallLease>, NotSent> {
        let mut shutdown = self.shutdown.subscribe();
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|shut| *shut) => Err(NotSent::Shutdown),
            () = cancelled => Err(NotSent::Cancelled),
            lease = target.0.lease() => lease.map_err(NotSent::Lease),
        }
    }

    /// Takes the entry of `ticket` out of its slot and drops its lease. `false` if it was
    /// gone already.
    pub(super) fn release(&self, ticket: &Ticket) -> bool {
        let removed = self
            .lock()
            .inst(&ticket.env, ticket.epoch)
            .map(|inst| inst.remove(ticket.entry));
        removed.and_then(|removed| removed.finish(self)).is_some()
    }

    /// A session reports its death.
    pub(super) fn session_ended(&self, env: &EnvironmentId, epoch: u64, session: u64) {
        let ended = {
            let mut state = self.lock();
            let Some(inst) = state.inst(env, epoch) else {
                return;
            };
            match &inst.link {
                Link::Live(live) if live.id == session => {
                    let live = Arc::clone(live);
                    inst.ended();
                    live
                }
                _ => return,
            }
        };
        drop(ended);
    }

    /// The live session of the ticket's slot, connecting if `mode` allows. Never takes the
    /// call permit.
    pub(super) async fn ensure_session(
        &self,
        ticket: &Ticket,
        mode: Mode,
    ) -> Result<Arc<Session>, SessionError> {
        let (mut done, started) = {
            let mut state = self.lock();
            let attempt = state.next();
            let inst = state
                .inst(&ticket.env, ticket.epoch)
                .ok_or(SessionError::Retired)?;
            if let Link::Live(session) = &inst.link {
                if !session.is_dead() {
                    return Ok(Arc::clone(session));
                }
                inst.ended();
            }
            if let Link::Connecting { done, .. } = &inst.link {
                (done.clone(), false)
            } else {
                if mode == Mode::Auto && inst.auto_connect_for == Some(inst.death_gen) {
                    return Err(SessionError::NoAutoReconnect);
                }
                // Only a lease holder connects.
                let provider = inst
                    .entries
                    .get(&ticket.entry)
                    .map(|entry| Arc::clone(&entry.provider))
                    .ok_or(SessionError::Retired)?;
                let (finished, done) = watch::channel(None);
                let attempted = Attempt {
                    env: ticket.env.clone(),
                    epoch: ticket.epoch,
                    attempt,
                    provider,
                    installed: inst.installed,
                    finished,
                };
                let pool = self.weak.upgrade().ok_or(SessionError::Retired)?;
                let task = self.runtime.spawn(pool.connect(attempted)).abort_handle();
                inst.link = Link::Connecting {
                    attempt,
                    task,
                    done: done.clone(),
                };
                inst.auto_connect_for = Some(inst.death_gen);
                (done, true)
            }
        };
        self.hooks.emit(if started {
            ProbeEvent::Connecting
        } else {
            ProbeEvent::JoinedConnecting
        });
        let connected = done
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|connected| connected.clone());
        match connected {
            Some(connected) => connected.map_err(SessionError::Connect),
            // The attempt was abandoned with the slot or its last lease.
            None => Err(SessionError::Retired),
        }
    }

    async fn connect(self: Arc<Self>, attempt: Attempt) {
        let provider = attempt.provider.as_ref();
        let bundle = self.config.bundle.as_ref();
        let connected = async {
            if !attempt.installed {
                install(provider, &attempt.env, bundle)
                    .await
                    .map_err(|error| ConnectFailure::Install(describe(&error)))?;
                if let Some(inst) = self.lock().inst(&attempt.env, attempt.epoch) {
                    inst.installed = true;
                }
            }
            connect(provider, &attempt.env, bundle, self.config.connect)
                .await
                .map_err(|error| ConnectFailure::Connect(describe(&error)))
        }
        .await;
        self.attach(&attempt, connected);
    }

    /// Attaches the connection if the slot still waits for this very attempt; otherwise it
    /// is dropped, which ends its exec.
    fn attach(&self, attempt: &Attempt, connected: Result<Connection, ConnectFailure>) {
        let unused = {
            let mut state = self.lock();
            let id = state.next();
            let inst = state.inst(&attempt.env, attempt.epoch).filter(|inst| {
                matches!(inst.link, Link::Connecting { attempt: current, .. } if current == attempt.attempt)
            });
            match (inst, connected) {
                (Some(inst), Ok(connection)) => {
                    let home = Home {
                        pool: self.weak.clone(),
                        env: attempt.env.clone(),
                        epoch: attempt.epoch,
                    };
                    let session = Session::start(id, home, connection);
                    inst.link = Link::Live(Arc::clone(&session));
                    attempt.finished.send_replace(Some(Ok(session)));
                    None
                }
                (Some(inst), Err(failure)) => {
                    inst.link = Link::None;
                    attempt.finished.send_replace(Some(Err(failure)));
                    None
                }
                (None, connected) => connected.ok(),
            }
        };
        if let Some(connection) = unused {
            let (stdin, frames, mut control) = connection.into_parts();
            let _ = control.kill();
            drop((stdin, frames, control));
        }
    }

    /// Starts the slot's watcher, or wakes it.
    pub(super) fn watch(&self, env: &EnvironmentId, inst: &mut SlotInst) {
        if inst.watcher.is_some() {
            inst.wake.notify_one();
            return;
        }
        let Some(pool) = self.weak.upgrade() else {
            return;
        };
        let task = settle::watch(pool, env.clone(), inst.epoch, Arc::clone(&inst.wake));
        inst.watcher = Some(self.runtime.spawn(task).abort_handle());
    }

    /// Closes the incarnation `incarnation` of `env` and every older one, now and for
    /// leases that arrive later. Does not wait: its return says nothing about the
    /// environment being destroyed or anything being stored.
    pub fn close(
        &self,
        env: &EnvironmentId,
        incarnation: Incarnation,
        reason: CloseReason,
    ) -> CloseReport {
        let closed = {
            let mut state = self.lock();
            let slot = state.slots.entry(env.clone()).or_default();
            slot.closed_through = slot.closed_through.max(Some(incarnation));
            slot.live
                .take_if(|inst| inst.incarnation <= incarnation)
                .map(|inst| (inst.incarnation, Retirement::new(inst, reason)))
        };
        let mut report = CloseReport::default();
        if let Some((incarnation, retirement)) = closed {
            report.closed.push(SessionKey {
                env: env.clone(),
                incarnation,
            });
            // Each lease is dropped here, after its call is reported.
            report.possibly_executed = retirement
                .stop()
                .iter()
                .filter_map(Entry::unconfirmed)
                .collect();
        }
        report
    }

    /// Closes every slot and admits nothing from now on.
    pub fn shutdown(&self) -> CloseReport {
        self.shutdown.send_replace(true);
        let slots: Vec<_> = self
            .lock()
            .slots
            .iter()
            .filter_map(|(env, slot)| Some((env.clone(), slot.live.as_ref()?.incarnation)))
            .collect();
        let mut report = CloseReport::default();
        for (env, incarnation) in slots {
            let closed = self.close(&env, incarnation, CloseReason::Shutdown);
            report.closed.extend(closed.closed);
            report.possibly_executed.extend(closed.possibly_executed);
        }
        report
    }

    /// A session with the target's executor for asking about calls, holding a lease until
    /// it is dropped. It does not take the call permit.
    ///
    /// # Errors
    /// No lease, or no session.
    pub async fn control(self: &Arc<Self>, target: &CloudTarget) -> Result<Control, NotSent> {
        let lease = self.lease(target, std::future::pending()).await?;
        let key = lease.key().clone();
        let admission = self
            .admit(lease, Kind::Control)
            .map_err(|(not_sent, _lease)| not_sent)?;
        // Before the first await, so that a dropped or failed attempt releases the lease.
        let guard = ControlGuard {
            pool: Arc::clone(self),
            ticket: admission.ticket,
        };
        let mut retired = admission.retired;
        let session = tokio::select! {
            biased;
            reason = retirement(&mut retired) => return Err(not_sent_after(reason)),
            session = self.ensure_session(&guard.ticket, Mode::Explicit) => session,
        };
        let session = session.map_err(|error| match error {
            SessionError::Connect(ConnectFailure::Install(detail)) => NotSent::Install(detail),
            SessionError::Connect(ConnectFailure::Connect(detail)) => NotSent::Connect(detail),
            SessionError::Retired => not_sent_after(retired_reason(&retired)),
            SessionError::NoAutoReconnect => NotSent::ConnectionLost,
        })?;
        Ok(Control {
            guard,
            key,
            session,
            retired,
        })
    }

    /// Takes over calls that may have run, each with a lease of the control's environment
    /// and incarnation. They are watched like the pool's own.
    ///
    /// # Errors
    /// Nothing is adopted and the leases are dropped.
    pub fn adopt(
        &self,
        control: &Control,
        calls: Vec<(UnconfirmedCall, Box<dyn CallLease>)>,
    ) -> Result<(), AdoptRejected> {
        let matching = calls.iter().all(|(_, lease)| lease.key() == &control.key);
        let calls: Vec<_> = calls
            .into_iter()
            .map(|(call, lease)| {
                let provider = lease.provider();
                (call, lease, provider)
            })
            .collect();
        let ticket = &control.guard.ticket;
        let mut state = self.lock();
        let next: Vec<u64> = calls.iter().map(|_| state.next()).collect();
        let same_pool = std::ptr::eq(Arc::as_ptr(&control.guard.pool), self);
        let inst = state.inst(&ticket.env, ticket.epoch).filter(|_| same_pool);
        let reason = match inst {
            Some(inst) if matching => {
                let deadline = Instant::now() + CALL_HORIZON;
                for ((call, lease, provider), entry) in calls.into_iter().zip(next) {
                    let stage = Stage::Unconfirmed {
                        cause: UnconfirmedCause::Adopted,
                        observed: call.last_observed,
                        deadline,
                    };
                    let info = CallInfo {
                        record_id: call.record_id,
                        run_id: call.run_id,
                        call_id: call.call_id,
                        parent_call_id: call.parent_call_id,
                        tool: call.tool,
                    };
                    inst.entries.insert(
                        entry,
                        Entry {
                            lease,
                            provider,
                            kind: Kind::Call { info, stage },
                        },
                    );
                }
                self.watch(&ticket.env, inst);
                return Ok(());
            }
            Some(_) => AdoptRejectReason::KeyMismatch,
            None => AdoptRejectReason::Retired,
        };
        drop(state);
        Err(AdoptRejected {
            calls: calls.into_iter().map(|(call, _, _)| call).collect(),
            reason,
        })
    }
}

struct Attempt {
    env: EnvironmentId,
    epoch: u64,
    attempt: u64,
    provider: Arc<dyn CloudProvider>,
    installed: bool,
    finished: watch::Sender<Option<Connected>>,
}

pub(super) struct ControlGuard {
    pool: Arc<SessionPool>,
    pub ticket: Ticket,
}

impl Drop for ControlGuard {
    fn drop(&mut self) {
        self.pool.release(&self.ticket);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ControlError {
    /// The request is over a bound and was not sent.
    #[error("the request is over a bound of the protocol")]
    InvalidRequest,
    /// The slot was closed or replaced; another incarnation is never asked.
    #[error("the control's incarnation is closed")]
    Retired,
    #[error("the session was lost: {0:?}")]
    Transport(DeathCause),
}

/// Asks about calls on one incarnation. Its answers are the executor's, uninterpreted.
pub struct Control {
    pub(super) guard: ControlGuard,
    key: SessionKey,
    pub(super) session: Arc<Session>,
    retired: watch::Receiver<Option<CloseReason>>,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Control")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl Control {
    #[must_use]
    pub fn key(&self) -> &SessionKey {
        &self.key
    }

    /// # Errors
    /// The id is not a record id, or no answer can be had.
    pub async fn query(
        &self,
        id: &str,
        parent_call_id: Option<&str>,
    ) -> Result<State, ControlError> {
        if !is_call_id(id) {
            return Err(ControlError::InvalidRequest);
        }
        self.unless_retired(self.session.query(id, parent_call_id.is_some()))
            .await
    }

    /// # Errors
    /// The request is over a bound, or no answer can be had.
    pub async fn list(&self, run_id: &str, call_ids: &[String]) -> Result<Listed, ControlError> {
        self.unless_retired(self.session.list(run_id, call_ids))
            .await
    }

    /// What the executor said when the session started; `None` once the session is gone.
    #[must_use]
    pub fn welcome(&self) -> Option<Welcome> {
        (self.retired.borrow().is_none() && !self.session.is_dead())
            .then(|| self.session.welcome.clone())
    }

    async fn unless_retired<T>(
        &self,
        asked: impl Future<Output = Result<T, ControlError>>,
    ) -> Result<T, ControlError> {
        let mut retired = self.retired.clone();
        tokio::select! {
            biased;
            _ = retirement(&mut retired) => Err(ControlError::Retired),
            answer = asked => answer,
        }
    }
}
