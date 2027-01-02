//! The single owner of one provider's cloud environments (ADR 0056).
//!
//! One task holds the cap, the ownership table, the writes held back and the operations in
//! flight; [`CloudControl`] only sends it messages, so none of that is shared. Storage calls
//! run on the blocking pool and are awaited in place, so the task handles nothing else
//! meanwhile. Provider calls are tasks of a [`JoinSet`] the actor owns.
//!
//! It restores the ledger and applies one complete list before it sends any change. Every
//! decision of the cap is delivered before the next message is handled, and each lane has at
//! most one request waiting, one slot reserved or one call in flight. It destroys the
//! environment of a lane it sees closed, and the environment a person disposes of after
//! looking at a list.
//!
//! It also puts the environment of an open lane to sleep once it was unused for a while; see
//! [`CloudControl::lease`] for how it is kept awake. One that was unused for 7 days is
//! destroyed, counted across restarts by the use records it keeps in the ledger.
//!
//! # Caller contract
//! Two actors of one database must not run at once: the storage fences only the writes of an
//! earlier restore epoch. Await [`CloudControl::stop`] before spawning the next one.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future;
use std::sync::Arc;
use std::time::Duration;

use cloud::{CloudError, CloudProvider, EnvState, EnvironmentId, EnvironmentInfo, EnvironmentName};
use config::CloudProviderKind;
use storage::cloud_ledger::{
    CloudBindingRead, DestroyOutcomeTag, EndCause, EnvEndRefusal, Epoch, IncarnationRead,
    LedgerNames, NewEnvEnd, ProviderTag, StartKey, WakeAbsentRefusal,
};
use storage::{StorageError, StorageHandle};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{self, JoinError, JoinSet};

use super::classify::{create_result, destroy_result, sleep_result, wake_result};
use super::gate::{GateFailure, GateProbe, GateRead};
use super::lease::{Key, LeaseBook, UseLease};
use super::observe::{Classes, ListContext, class_of, plan_list};
use super::ownership::{EndedBy, Ownership, OwnershipTable, derive};
use super::{Condition, NoOpCause, OpResult};
use crate::cap::{
    Attribution, CapBook, CapLimits, CapSnapshot, Decision, EnvKey, Event, Evidence, ObligationId,
    OpRef, Refusal, ReservationId, RunKey, StartKind, ThreadKey, TicketId, WaiveError, WaiveReport,
};
use crate::ledger::{HumanWaiver, LedgerIssue, apply_restore, plan_restore, record_waiver};

mod destroy;
mod dispose;
mod expiry;
mod idle;
mod start;
mod testing;
mod uses;

#[cfg(test)]
pub(super) use destroy::DESTROY_OP;
use destroy::{AutoDestroy, CloseSeen, DestroyFlight, HeldDestroy};
pub use dispose::{Disposal, DisposeOutcome, Observation, ObservationId, Observed};
use idle::{Probing, Tracked};
#[cfg(test)]
pub(super) use start::START_OP;
use start::{BindingRefusal, Flight, Start, StartReply, refusal_of};
pub use start::{OpenOutcome, WakeStep};
use testing::Noted;
#[cfg(test)]
pub(super) use testing::{IdleEvents, SyncPoints};

/// Ends the sessions that reach one environment.
pub trait SessionRetire: Send + Sync {
    /// Called on the actor: it must not block.
    fn close(&self, env: &EnvironmentId, incarnation: u32);

    /// Whether this process closed this incarnation of the environment or a later one, so
    /// that no session can reach it any more. Called on the actor: it must not block.
    fn closed(&self, env: &EnvironmentId, incarnation: u32) -> bool;
}

/// Names the environment of a lane that has none.
pub trait NameSource {
    /// Called on the actor: it must not block.
    fn next(&mut self) -> EnvironmentName;

    /// Whether an environment of this name is one of this install. Called on the actor: it
    /// must not block.
    fn is_ours(&self, name: &EnvironmentName) -> bool;
}

const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
const NAME_SUFFIX_CHARS: usize = 16;

/// `prefix` followed by 16 random base32 characters. The prefix of the product is
/// `ev-<install>-`.
#[derive(Debug, Clone)]
pub struct RandomNames {
    prefix: String,
}

impl RandomNames {
    /// # Errors
    /// Names with this prefix would not be environment names.
    pub fn new(prefix: impl Into<String>) -> Result<Self, CloudError> {
        let prefix = prefix.into();
        // With a digit: the suffix may start with one, and a name may not.
        EnvironmentName::new(format!("{prefix}{}", "2".repeat(NAME_SUFFIX_CHARS)))?;
        Ok(Self { prefix })
    }
}

impl NameSource for RandomNames {
    fn next(&mut self) -> EnvironmentName {
        let mut bytes = [0; NAME_SUFFIX_CHARS];
        // The standard library panics on the same failure when it seeds a hash map.
        getrandom::fill(&mut bytes).expect("random source unavailable");
        let suffix: String = bytes
            .iter()
            .map(|byte| char::from(BASE32[usize::from(byte % 32)]))
            .collect();
        EnvironmentName::new(format!("{}{suffix}", self.prefix)).expect("checked by new")
    }

    fn is_ours(&self, name: &EnvironmentName) -> bool {
        name.as_str().starts_with(&self.prefix)
    }
}

/// What one actor works on.
pub struct ControlDeps {
    pub store: StorageHandle,
    pub provider: Arc<dyn CloudProvider>,
    pub limits: Box<dyn CapLimits + Send>,
    pub retire: Arc<dyn SessionRetire>,
    pub names: Box<dyn NameSource + Send>,
    /// The number of requests that may wait for the actor.
    pub mailbox: usize,
    /// The leases and gates of the process, which one actor after another works on. Its clock
    /// is the clock of the actor.
    pub leases: Arc<LeaseBook>,
    pub gate: Arc<dyn GateProbe>,
    #[cfg(test)]
    pub(crate) sync: SyncPoints,
}

/// Why the actor does nothing any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaltCause {
    LedgerCorrupt,
    /// The restore could not read the ledger.
    Storage,
    /// A later restore of the same database exists.
    StaleEpoch,
    StorageClosed,
}

/// Whether changes may be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// No complete list has been applied yet.
    AwaitingList,
    Open,
    Halted(HaltCause),
}

/// Why a request, or one step of it, was not carried out. Nothing was sent for that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRefusal {
    NotReady,
    Halted(HaltCause),
    Stopped,
    /// The thread is local.
    NotCloud,
    OtherProvider,
    /// No create or fork of the lane took effect.
    NotOpened,
    /// A create or fork of the lane may have taken effect.
    OwnershipUnproven,
    Closed,
    Ended,
    Quarantined,
    Busy,
    /// The record of a create could not be written yet, so nothing may follow it.
    PendingWrite,
    AtCap,
    SettingsUnavailable,
    /// The lane already waits for a slot or holds one.
    Duplicate,
    NameTaken,
    Waive(WaiveError),
    Storage,
    /// The observation is not the current one, does not show the environment as named, or
    /// the environment changed after it.
    Stale,
    /// No person may destroy it here: this install did not name it, or only rows that do not
    /// tell whose it is name it.
    NotDisposable,
    /// This process closed the sessions of the environment: it starts nothing on it.
    SessionsClosed,
    /// The environment is not known to be awake, so no lease is granted on it.
    NotAwake,
}

/// What the actor holds, as of one moment.
#[derive(Debug, Clone)]
pub struct ControlSnapshot {
    pub gate: Gate,
    pub cap: CapSnapshot,
    pub owned: OwnershipTable,
    /// The environments of the last applied list that the ledger does not name.
    pub unattributed: Vec<RunKey>,
    pub conditions: Vec<Condition>,
    pub issues: Vec<LedgerIssue>,
    /// What the last applied list shows, to be disposed of; `None` before the first list and
    /// once the actor is halted.
    pub observation: Option<Observation>,
}

type Reply<T> = oneshot::Sender<Result<T, ControlRefusal>>;

enum Message {
    Open {
        thread_id: String,
        reply: Reply<OpenOutcome>,
    },
    Wake {
        thread_id: String,
        reply: Reply<OpResult>,
    },
    Sleep {
        thread_id: String,
        reply: Reply<OpResult>,
    },
    Waive {
        by: HumanWaiver,
        id: ObligationId,
        reply: Reply<WaiveReport>,
    },
    Reconcile {
        reply: Reply<()>,
    },
    Dispose {
        by: HumanWaiver,
        disposal: Disposal,
        reply: Reply<DisposeOutcome>,
    },
    Snapshot {
        reply: Reply<ControlSnapshot>,
    },
    Lease {
        thread_id: String,
        incarnation: u32,
        reply: Reply<UseLease>,
    },
}

/// The handle of one actor. A request is refused with [`ControlRefusal::Busy`] when the
/// mailbox is full and with [`ControlRefusal::Stopped`] once the actor is gone.
#[derive(Clone)]
pub struct CloudControl {
    mailbox: mpsc::Sender<Message>,
    /// Not sent through the mailbox, so that a full mailbox does not delay it.
    stop: watch::Sender<bool>,
    done: watch::Receiver<bool>,
    /// How many destroys were answered and handled.
    #[cfg(test)]
    destroys_done: watch::Receiver<u64>,
    #[cfg(test)]
    events: watch::Receiver<IdleEvents>,
}

impl CloudControl {
    /// Starts the actor on the current Tokio runtime. It stops when every handle is gone.
    #[must_use]
    pub fn spawn(deps: ControlDeps) -> Self {
        let (mailbox, requests) = mpsc::channel(deps.mailbox.max(1));
        let (stop, stopping) = watch::channel(false);
        let (finished, done) = watch::channel(false);
        let actor = Actor::new(deps, stopping.clone());
        #[cfg(test)]
        let (destroys_done, events) = (actor.destroys_done.subscribe(), actor.events.subscribe());
        tokio::spawn(actor.run(requests, stopping, finished));
        Self {
            mailbox,
            stop,
            done,
            #[cfg(test)]
            destroys_done,
            #[cfg(test)]
            events,
        }
    }

    /// Creates the environment of a lane that has none and leaves it awake, or wakes the
    /// one it owns. It waits while the cap is reached.
    ///
    /// # Errors
    /// Nothing was sent. Once a create was sent the answer is an [`OpenOutcome`].
    pub async fn open(&self, thread_id: String) -> Result<OpenOutcome, ControlRefusal> {
        self.call(|reply| Message::Open { thread_id, reply }).await
    }

    /// Wakes the environment the lane owns. It waits while the cap is reached.
    ///
    /// # Errors
    /// Nothing was sent.
    pub async fn wake(&self, thread_id: String) -> Result<OpResult, ControlRefusal> {
        self.call(|reply| Message::Wake { thread_id, reply }).await
    }

    /// Puts the environment of the lane to sleep.
    ///
    /// # Errors
    /// Nothing was sent.
    pub async fn sleep(&self, thread_id: String) -> Result<OpResult, ControlRefusal> {
        self.call(|reply| Message::Sleep { thread_id, reply }).await
    }

    /// Records a human's waiver and then stops counting the obligation.
    ///
    /// # Errors
    /// The obligation is still counted.
    pub async fn waive(
        &self,
        by: HumanWaiver,
        id: ObligationId,
    ) -> Result<WaiveReport, ControlRefusal> {
        self.call(|reply| Message::Waive { by, id, reply }).await
    }

    /// Retries the writes held back, reads the closes of lanes, sends the destroys that are
    /// due, tries again the records of the destroys of unused environments that failed and
    /// applies one list. A failed list is shown as [`Condition::ListFailed`].
    ///
    /// # Errors
    /// The actor is halted or stopped, or the bindings cannot be read.
    pub async fn reconcile(&self) -> Result<(), ControlRefusal> {
        self.call(|reply| Message::Reconcile { reply }).await
    }

    /// Destroys the environment a person picked from an observation. A lane that is open
    /// keeps its lane and loses the environment: its sessions are closed before the destroy
    /// is recorded.
    ///
    /// # Errors
    /// Nothing was sent. When a lane's destroy could not be recorded, its sessions stay
    /// closed until the process is restarted; a person may dispose of it again.
    pub async fn dispose(
        &self,
        by: HumanWaiver,
        disposal: Disposal,
    ) -> Result<DisposeOutcome, ControlRefusal> {
        self.call(|reply| Message::Dispose {
            by,
            disposal,
            reply,
        })
        .await
    }

    /// Marks the environment of an incarnation as in use until the lease is dropped: it is
    /// not put to sleep by itself meanwhile, and counts as used up to the drop. A person can
    /// still put it to sleep or dispose of it. It wakes nothing. When the use record of the
    /// environment is 10 minutes old or older it is saved before the lease is granted.
    ///
    /// # Errors
    /// No lease was granted: the environment is not the lane's, something goes on with it, it
    /// is not known to be awake ([`ControlRefusal::NotAwake`]), or the record could not be
    /// saved ([`ControlRefusal::Storage`]).
    pub async fn lease(
        &self,
        thread_id: String,
        incarnation: u32,
    ) -> Result<UseLease, ControlRefusal> {
        self.call(|reply| Message::Lease {
            thread_id,
            incarnation,
            reply,
        })
        .await
    }

    /// # Errors
    /// The mailbox is full or the actor is stopped.
    pub async fn snapshot(&self) -> Result<ControlSnapshot, ControlRefusal> {
        self.call(|reply| Message::Snapshot { reply }).await
    }

    /// Stops the actor and returns once its provider calls have ended. A call that was in
    /// flight is answered as unknown and nothing is recorded about it. An actor that did not
    /// halt then saves the uses and holds its records do not have yet.
    pub async fn stop(&self) {
        self.stop.send_replace(true);
        // An actor that is gone already dropped the sender.
        let _ = self.done.clone().wait_for(|done| *done).await;
    }

    /// Waits until the answers of `count` destroys were handled.
    #[cfg(test)]
    pub(super) async fn destroys_settled(&self, count: u64) {
        let mut destroys = self.destroys_done.clone();
        destroys
            .wait_for(|done| *done >= count)
            .await
            .expect("the actor is gone");
    }

    /// Waits until what the actor has done satisfies `done`, and returns it.
    #[cfg(test)]
    pub(super) async fn events_when(&self, done: impl Fn(&IdleEvents) -> bool) -> IdleEvents {
        let mut events = self.events.clone();
        *events
            .wait_for(|events| done(events))
            .await
            .expect("the actor is gone")
    }

    #[cfg(test)]
    pub(super) fn events(&self) -> IdleEvents {
        *self.events.borrow()
    }

    /// Turns true when the actor ran to its end, for a scenario that drops every handle.
    #[cfg(test)]
    pub(super) fn ending(&self) -> watch::Receiver<bool> {
        self.done.clone()
    }

    /// Whether the actor ran to its end, rather than panicking on the way.
    #[cfg(test)]
    pub(super) fn ended_cleanly(&self) -> bool {
        *self.done.borrow()
    }

    async fn call<T>(
        &self,
        message: impl FnOnce(Reply<T>) -> Message,
    ) -> Result<T, ControlRefusal> {
        let (reply, answer) = oneshot::channel();
        self.mailbox
            .try_send(message(reply))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => ControlRefusal::Busy,
                mpsc::error::TrySendError::Closed(_) => ControlRefusal::Stopped,
            })?;
        answer.await.unwrap_or(Err(ControlRefusal::Stopped))
    }
}

/// What a provider task returns.
enum Answer {
    Create(Result<EnvironmentInfo, CloudError>),
    Wake(Result<(), CloudError>),
    Sleep(Result<(), CloudError>),
    Destroy(Result<(), CloudError>),
    List(Result<Vec<EnvironmentInfo>, CloudError>),
    Gate(GateRead),
}

struct Sleep {
    thread: ThreadKey,
    incarnation: u32,
    env: EnvKey,
    /// `None` when the actor put an unused environment to sleep by itself.
    reply: Option<Reply<OpResult>>,
}

struct ListFlight {
    task: task::Id,
    seq: u64,
    waiting: Vec<Reply<()>>,
}

/// A record of what a provider showed. While the storage fails it, it is held back: its
/// environment stays busy and the cap is not told.
struct Held {
    thread: ThreadKey,
    incarnation: u32,
    env: EnvKey,
    write: Write,
}

enum Write {
    /// The lane no longer owns the environment.
    End(EndCause),
    /// What a create or wake did.
    Outcome { op: OpRef, result: OpResult },
    /// A wake that found no environment: its outcome and the end, in one record.
    WakeAbsent(OpRef),
}

/// What became of a [`Held`] record.
#[derive(Debug, Clone, Copy)]
enum Written {
    /// Recorded, or refused for good.
    Done,
    Held,
    Halted(HaltCause),
}

/// The answer of the ledger to a [`Held`] record.
enum Recorded {
    Committed,
    Refused,
    StaleEpoch,
}

struct Actor {
    store: StorageHandle,
    provider: Arc<dyn CloudProvider>,
    kind: CloudProviderKind,
    limits: Box<dyn CapLimits + Send>,
    retire: Arc<dyn SessionRetire>,
    stop: watch::Receiver<bool>,
    book: CapBook,
    epoch: Epoch,
    gate: Gate,
    owned: OwnershipTable,
    names: LedgerNames,
    name_source: Box<dyn NameSource + Send>,
    issues: Vec<LedgerIssue>,
    /// Those that arose while running; the writes held back are shown from `pending`.
    conditions: Vec<Condition>,
    unattributed: Vec<RunKey>,
    /// The incarnations whose sessions were closed.
    retired: BTreeSet<(ThreadKey, u32)>,
    pending: VecDeque<Held>,
    /// The number of lists sent.
    seq: u64,
    /// The number of the latest list already sent when an environment last changed.
    changed: BTreeMap<EnvKey, u64>,
    /// The decisions of the cap that are still to be delivered.
    outbox: VecDeque<Decision>,
    /// The requests in the queue of the cap, including those granted and not yet delivered.
    waiting: BTreeMap<TicketId, Start>,
    tasks: JoinSet<Answer>,
    sleeps: BTreeMap<task::Id, Sleep>,
    starts: BTreeMap<task::Id, Flight>,
    list: Option<ListFlight>,
    /// The closed lanes the actor knows of.
    closes: BTreeMap<ThreadKey, CloseSeen>,
    /// The incarnations of lanes closed while running whose destroy is not recorded yet.
    auto: BTreeMap<(ThreadKey, u32), AutoDestroy>,
    destroys: BTreeMap<task::Id, DestroyFlight>,
    held_destroys: VecDeque<HeldDestroy>,
    /// The environments a person asked to destroy while no lane had them.
    disposed: BTreeSet<EnvKey>,
    /// An incarnation row cannot be read.
    ambiguous: bool,
    /// Tells the observations of this actor from those of any other.
    nonce: u128,
    /// Of the last applied list.
    observation: Option<Observation>,
    leases: Arc<LeaseBook>,
    prober: Arc<dyn GateProbe>,
    /// The environments that may be put to sleep.
    idle: BTreeMap<Key, Tracked>,
    probes: BTreeMap<task::Id, Probing>,
    /// When the ledger was restored, by the monotonic clock.
    restored: Duration,
    /// The keys whose record is to be written before the step in progress ends.
    marked: BTreeSet<Key>,
    /// Numbers the changes of power states.
    power_changes: u64,
    #[cfg(test)]
    sync: SyncPoints,
    #[cfg(test)]
    events: watch::Sender<IdleEvents>,
    #[cfg(test)]
    destroys_done: watch::Sender<u64>,
}

impl Actor {
    /// An actor that has not restored its ledger yet.
    fn new(deps: ControlDeps, stop: watch::Receiver<bool>) -> Self {
        let kind = deps.provider.kind();
        let mut nonce = [0; 16];
        // The standard library panics on the same failure when it seeds a hash map.
        getrandom::fill(&mut nonce).expect("random source unavailable");
        Self {
            store: deps.store,
            provider: deps.provider,
            kind,
            limits: deps.limits,
            retire: deps.retire,
            stop,
            book: CapBook::new(),
            epoch: Epoch(0),
            gate: Gate::AwaitingList,
            owned: OwnershipTable::default(),
            names: LedgerNames::default(),
            name_source: deps.names,
            issues: Vec::new(),
            conditions: Vec::new(),
            unattributed: Vec::new(),
            retired: BTreeSet::new(),
            pending: VecDeque::new(),
            seq: 0,
            changed: BTreeMap::new(),
            outbox: VecDeque::new(),
            waiting: BTreeMap::new(),
            tasks: JoinSet::new(),
            sleeps: BTreeMap::new(),
            starts: BTreeMap::new(),
            list: None,
            closes: BTreeMap::new(),
            auto: BTreeMap::new(),
            destroys: BTreeMap::new(),
            held_destroys: VecDeque::new(),
            disposed: BTreeSet::new(),
            ambiguous: false,
            nonce: u128::from_le_bytes(nonce),
            observation: None,
            leases: deps.leases,
            prober: deps.gate,
            idle: BTreeMap::new(),
            probes: BTreeMap::new(),
            restored: Duration::ZERO,
            marked: BTreeSet::new(),
            power_changes: 0,
            #[cfg(test)]
            sync: deps.sync,
            #[cfg(test)]
            events: watch::Sender::new(IdleEvents::default()),
            #[cfg(test)]
            destroys_done: watch::Sender::new(0),
        }
    }

    async fn run(
        mut self,
        mut requests: mpsc::Receiver<Message>,
        mut stop: watch::Receiver<bool>,
        finished: watch::Sender<bool>,
    ) {
        self.restore().await;
        self.advance().await;
        loop {
            let deadline = self.next_deadline();
            let clock = Arc::clone(self.leases.clock());
            let timer = async move {
                match deadline {
                    Some(at) => clock.wait_until(at).await,
                    None => future::pending().await,
                }
            };
            let leases = Arc::clone(&self.leases);
            tokio::select! {
                biased;
                // Also when every handle is gone.
                _ = async { stop.wait_for(|stop| *stop).await.is_ok() } => break,
                Some(joined) = self.tasks.join_next_with_id() => {
                    self.noted(Noted::Step);
                    self.joined(joined).await;
                }
                () = timer => {
                    self.noted(Noted::Step);
                    self.settle().await;
                    self.tick().await;
                }
                // A drop or a note may have moved the next deadline.
                () = leases.notified() => self.noted(Noted::Step),
                request = requests.recv() => match request {
                    Some(request) => {
                        self.noted(Noted::Step);
                        // What was given up on while idle must not stand before it.
                        self.settle().await;
                        self.handle(request).await;
                    }
                    None => break,
                },
            }
            self.advance().await;
        }
        requests.close();
        self.abandon(ControlRefusal::Stopped).await;
        // The queued requests learn of the stop from their dropped replies.
        drop(requests);
        self.save_on_stop().await;
        drop(self);
        finished.send_replace(true);
    }

    fn now_ns(&self) -> i64 {
        self.leases.clock().now_ns()
    }

    // `&mut` for the same reason as `record`.
    #[cfg_attr(not(test), allow(unused_variables))]
    fn noted(&mut self, what: Noted) {
        #[cfg(test)]
        self.events.send_modify(|events| events.note(what));
    }

    async fn restore(&mut self) {
        let at_ns = self.now_ns();
        let restore = blocking(&self.store, move |store| store.begin_cloud_restore(at_ns)).await;
        let restore = match restore {
            Ok(Ok(restore)) => restore,
            Ok(Err(_)) => return self.halt(HaltCause::LedgerCorrupt).await,
            Err(error) => return self.halt(restore_halt(&error)).await,
        };
        self.epoch = restore.mark.epoch;
        let report = apply_restore(&mut self.book, plan_restore(&restore), &*self.limits);
        self.outbox.extend(report.decisions);
        self.issues = report.issues;
        let records = match blocking(&self.store, StorageHandle::cloud_ownership).await {
            Ok(records) => records,
            Err(error) => return self.halt(restore_halt(&error)).await,
        };
        let bindings = match blocking(&self.store, StorageHandle::cloud_bindings).await {
            Ok(bindings) => bindings,
            Err(error) => return self.halt(restore_halt(&error)).await,
        };
        let uses = match blocking(&self.store, StorageHandle::cloud_env_uses).await {
            Ok(uses) => uses,
            Err(error) => return self.halt(restore_halt(&error)).await,
        };
        self.owned = derive(self.kind, &restore.ledger, &bindings, &records);
        self.disposed = dispose::disposed(&records.destroys);
        self.ambiguous = restore
            .ledger
            .incarnations
            .iter()
            .any(|row| matches!(row, IncarnationRead::Unreadable { .. }));
        self.names = records.names;
        self.closes = bindings
            .iter()
            .filter_map(closed_lane)
            .map(|thread| (thread, CloseSeen::AtRestore))
            .collect();
        let over: Vec<_> = self
            .owned
            .incarnations
            .iter()
            .filter(|(_, entry)| {
                matches!(
                    entry.state,
                    Ownership::Ended(_) | Ownership::Closed | Ownership::Superseded
                )
            })
            .map(|(key, _)| key.clone())
            .collect();
        for (thread, incarnation) in over {
            self.close_sessions(thread, incarnation);
        }
        self.track_restored(uses);
        self.send_list(None);
    }

    async fn handle(&mut self, request: Message) {
        match request {
            Message::Open { thread_id, reply } => {
                let reply = StartReply::Open {
                    reply,
                    created: None,
                };
                self.begin(thread_id, reply).await;
            }
            Message::Wake { thread_id, reply } => {
                self.begin(thread_id, StartReply::Wake(reply)).await;
            }
            Message::Sleep { thread_id, reply } => self.sleep(thread_id, reply).await,
            Message::Waive { by, id, reply } => {
                let waived = self.waive(by, id).await;
                let _ = reply.send(waived);
            }
            Message::Reconcile { reply } => self.reconcile(reply).await,
            Message::Dispose {
                by,
                disposal,
                reply,
            } => self.dispose(by, disposal, reply).await,
            Message::Snapshot { reply } => {
                let _ = reply.send(Ok(self.snapshot()));
            }
            Message::Lease {
                thread_id,
                incarnation,
                reply,
            } => {
                let checked = match self.lease_check(thread_id, incarnation).await {
                    Ok(key) => self.save_before_lease(&key).await.map(|()| key),
                    Err(refusal) => Err(refusal),
                };
                // Released again at once when nobody waits for it any more.
                let _ = reply.send(checked.map(|key| {
                    let lease = self.leases.grant(key.clone());
                    self.forget_retry_if_used(&key);
                    lease
                }));
            }
        }
    }

    async fn joined(&mut self, joined: Result<(task::Id, Answer), JoinError>) {
        // A task that did not return leaves the effect of its call unknown.
        let (task, answer) = match joined {
            Ok((task, answer)) => (task, Some(answer)),
            Err(error) => (error.id(), None),
        };
        if let Some(flight) = self.list.take_if(|flight| flight.task == task) {
            let listed = match answer {
                Some(Answer::List(listed)) => listed.ok(),
                _ => None,
            };
            self.listed(flight, listed).await;
        } else if let Some(flight) = self.starts.remove(&task) {
            let result = match answer {
                Some(Answer::Create(answer)) => create_result(answer.as_ref()),
                Some(Answer::Wake(answer)) => wake_result(answer.as_ref().map(|&()| ())),
                _ => OpResult::Unknown,
            };
            self.started(flight, result).await;
        } else if let Some(flight) = self.destroys.remove(&task) {
            let result = match answer {
                Some(Answer::Destroy(answer)) => destroy_result(answer.as_ref().map(|&()| ())),
                _ => DestroyOutcomeTag::Unknown,
            };
            self.destroyed(flight, result).await;
        } else if let Some(sleep) = self.sleeps.remove(&task) {
            let answer = match answer {
                Some(Answer::Sleep(answer)) => Some(answer),
                _ => None,
            };
            self.slept(sleep, answer).await;
        } else if let Some(probe) = self.probes.remove(&task) {
            let read = match answer {
                Some(Answer::Gate(read)) => read,
                _ => GateRead::Failed(GateFailure::Other),
            };
            self.probed(probe, read).await;
        }
    }

    async fn sleep(&mut self, thread_id: String, reply: Reply<OpResult>) {
        let (thread, incarnation, env) = match self.sleep_target(thread_id).await {
            Ok(target) => target,
            Err(refusal) => {
                let _ = reply.send(Err(refusal.refusal()));
                return;
            }
        };
        // The stop may have arrived while the binding was read.
        if *self.stop.borrow() {
            let _ = reply.send(Err(ControlRefusal::Stopped));
            return;
        }
        self.send_sleep((thread, incarnation), env, Some(reply));
    }

    fn send_sleep(&mut self, key: Key, env: EnvKey, reply: Option<Reply<OpResult>>) {
        if reply.is_none() {
            self.noted(Noted::AutoSleep);
        }
        self.changed.insert(env.clone(), self.seq);
        self.set_power(&key, None);
        let (thread, incarnation) = key;
        let provider = Arc::clone(&self.provider);
        let id = EnvironmentId::new(env.name.as_str());
        let task = self
            .tasks
            .spawn(async move { Answer::Sleep(provider.sleep(&id).await) });
        self.sleeps.insert(
            task.id(),
            Sleep {
                thread,
                incarnation,
                env,
                reply,
            },
        );
    }

    /// The environment a sleep of the lane may be sent to.
    async fn sleep_target(
        &mut self,
        thread_id: String,
    ) -> Result<(ThreadKey, u32, EnvKey), BindingRefusal> {
        self.open_gate()?;
        let thread = ThreadKey(thread_id);
        #[cfg(test)]
        if let Some(error) = self.sync.sleep_binding().await {
            return Err(self.storage_failed(&error).await.into());
        }
        self.read_lane_binding(&thread).await?;
        let (incarnation, entry) = self.latest(&thread).ok_or(ControlRefusal::NotOpened)?;
        // Before busy: an ended lane stays ended while its destroy is in flight.
        if matches!(entry.state, Ownership::Ended(_)) {
            return Err(ControlRefusal::Ended.into());
        }
        let queued = || self.waiting.values().any(|start| start.env == entry.env);
        if self.busy().contains(&entry.env) || queued() {
            return Err(ControlRefusal::Busy.into());
        }
        match refusal_of(entry.state) {
            None => {
                let env = entry.env.clone();
                Ok((thread, incarnation, env))
            }
            Some(refusal) => Err(refusal.into()),
        }
    }

    async fn slept(&mut self, sleep: Sleep, answer: Option<Result<(), CloudError>>) {
        let result = answer.map_or(OpResult::Unknown, |answer| {
            sleep_result(answer.as_ref().map(|&()| ()))
        });
        self.changed.insert(sleep.env.clone(), self.seq);
        match result {
            OpResult::Effect { state } => {
                self.set_power(&(sleep.thread, sleep.incarnation), Some(state));
                self.apply(vec![not_running(&sleep.env)]);
            }
            OpResult::NoOp(NoOpCause::Absent) => {
                let held = Held {
                    thread: sleep.thread,
                    incarnation: sleep.incarnation,
                    env: sleep.env,
                    write: Write::End(EndCause::NotFound),
                };
                let mut events = Vec::new();
                self.write(held, &mut events).await;
                self.apply(events);
            }
            // The state stays unknown until a list or a wake shows it.
            OpResult::NoOp(_) | OpResult::Unknown => {}
        }
        if let Some(reply) = sleep.reply {
            let _ = reply.send(Ok(result));
        }
        self.noted(Noted::Slept);
    }

    async fn waive(
        &mut self,
        by: HumanWaiver,
        id: ObligationId,
    ) -> Result<WaiveReport, ControlRefusal> {
        self.open_gate()?;
        let (at_ns, target) = (self.now_ns(), id.clone());
        let recorded = blocking(&self.store, move |store| {
            record_waiver(store, &by, &target, at_ns)
        })
        .await;
        let waiver = match recorded {
            Ok(Ok(waiver)) => waiver,
            Ok(Err(refused)) => return Err(ControlRefusal::Waive(refused)),
            Err(error) => return Err(self.storage_failed(&error).await),
        };
        match self.book.waive(&id, waiver, &*self.limits) {
            Ok((report, decisions)) => {
                self.outbox.extend(decisions);
                Ok(report)
            }
            Err(refused) => {
                self.conditions.push(Condition::WaiverNotApplied { id });
                Err(ControlRefusal::Waive(refused))
            }
        }
    }

    async fn reconcile(&mut self, reply: Reply<()>) {
        if let Gate::Halted(cause) = self.gate {
            let _ = reply.send(Err(ControlRefusal::Halted(cause)));
            return;
        }
        for held in std::mem::take(&mut self.pending) {
            let mut events = Vec::new();
            self.write(held, &mut events).await;
            self.apply(events);
            if let Gate::Halted(cause) = self.gate {
                let _ = reply.send(Err(ControlRefusal::Halted(cause)));
                return;
            }
        }
        for held in std::mem::take(&mut self.held_destroys) {
            self.write_destroy(held).await;
            if let Gate::Halted(cause) = self.gate {
                let _ = reply.send(Err(ControlRefusal::Halted(cause)));
                return;
            }
        }
        let bindings = match blocking(&self.store, StorageHandle::cloud_bindings).await {
            Ok(bindings) => bindings,
            Err(error) => {
                let refusal = self.storage_failed(&error).await;
                let _ = reply.send(Err(refusal));
                return;
            }
        };
        self.retire_closed(bindings.iter().filter_map(closed_lane).collect());
        self.destroy_closed(true).await;
        if self.may_send().is_ok() {
            self.retry_idle_destroys().await;
        }
        if let Gate::Halted(cause) = self.gate {
            let _ = reply.send(Err(ControlRefusal::Halted(cause)));
            return;
        }
        self.send_list(Some(reply));
    }

    /// Sends one list, or waits for the one in flight: there is never a second one.
    fn send_list(&mut self, reply: Option<Reply<()>>) {
        if let Some(flight) = &mut self.list {
            flight.waiting.extend(reply);
            return;
        }
        // Nothing is asked of the provider by a halted actor.
        if let Gate::Halted(cause) = self.gate {
            if let Some(reply) = reply {
                let _ = reply.send(Err(ControlRefusal::Halted(cause)));
            }
            return;
        }
        // The stop may have arrived while the bindings were read.
        if *self.stop.borrow() {
            if let Some(reply) = reply {
                let _ = reply.send(Err(ControlRefusal::Stopped));
            }
            return;
        }
        self.seq += 1;
        let provider = Arc::clone(&self.provider);
        let task = self
            .tasks
            .spawn(async move { Answer::List(provider.list().await) });
        self.list = Some(ListFlight {
            task: task.id(),
            seq: self.seq,
            waiting: reply.into_iter().collect(),
        });
    }

    async fn listed(&mut self, flight: ListFlight, listed: Option<Vec<EnvironmentInfo>>) {
        self.conditions
            .retain(|condition| *condition != Condition::ListFailed);
        match listed {
            Some(listed) => self.apply_list(flight.seq, &listed).await,
            None => self.conditions.push(Condition::ListFailed),
        }
        let answer = match self.gate {
            Gate::Halted(cause) => Err(ControlRefusal::Halted(cause)),
            Gate::AwaitingList | Gate::Open => Ok(()),
        };
        for reply in flight.waiting {
            let _ = reply.send(answer);
        }
    }

    async fn apply_list(&mut self, seq: u64, listed: &[EnvironmentInfo]) {
        let running = self.book.snapshot().running;
        let busy = self.busy();
        let plan = plan_list(
            &ListContext {
                provider: self.kind,
                seq,
                changed: &self.changed,
                busy: &busy,
                running: &running,
                owned: &self.owned,
                names: &self.names,
            },
            listed,
        );
        self.unattributed = plan.unattributed;
        let mut events = plan.events;
        let gone: Vec<EnvKey> = plan.ended.iter().map(|ended| ended.env.clone()).collect();
        // One batch for the whole list, ends included: a waiting request must not be granted
        // a slot on a part of it.
        for ended in plan.ended {
            // Added back once the end is recorded.
            let held_back = not_running(&ended.env);
            events.retain(|event| *event != held_back);
            let held = Held {
                thread: ended.thread,
                incarnation: ended.incarnation,
                env: ended.env,
                write: Write::End(EndCause::Absent),
            };
            if let Written::Halted(_) = self.write(held, &mut events).await {
                return;
            }
        }
        self.apply(events);
        self.gate = Gate::Open;
        self.noted(Noted::Listed);
        self.powered_by_list(&plan.observed, &gone);
        self.observe(seq, plan.observed);
    }

    /// Records what a provider showed and only then updates the ownership table. `events`
    /// receives what the cap is to be told, which the caller applies: that pass also decides
    /// about the requests left after a retirement. A write the storage fails is held back;
    /// one the ledger refuses quarantines the environment.
    async fn write(&mut self, held: Held, events: &mut Vec<Event>) -> Written {
        match self.record(&held).await {
            Ok(Recorded::Committed) => {
                self.changed.insert(held.env.clone(), self.seq);
                self.committed(held, events);
                Written::Done
            }
            Ok(Recorded::Refused) => {
                self.changed.insert(held.env.clone(), self.seq);
                self.refused(held, events);
                Written::Done
            }
            Ok(Recorded::StaleEpoch) => {
                self.halt(HaltCause::StaleEpoch).await;
                Written::Halted(HaltCause::StaleEpoch)
            }
            Err(StorageError::WriterClosed) => {
                self.halt(HaltCause::StorageClosed).await;
                Written::Halted(HaltCause::StorageClosed)
            }
            Err(_) => {
                self.pending.push_back(held);
                Written::Held
            }
        }
    }

    // `&mut` although nothing changes: the actor is `Send` and not `Sync`.
    async fn record(&mut self, held: &Held) -> Result<Recorded, StorageError> {
        let (epoch, at_ns) = (self.epoch, self.now_ns());
        let key = |op: &OpRef| StartKey {
            thread_id: op.thread.0.clone(),
            incarnation: op.incarnation,
            op_id: op.op.0,
        };
        match &held.write {
            Write::End(cause) => {
                let end = NewEnvEnd {
                    thread_id: held.thread.0.clone(),
                    incarnation: held.incarnation,
                    cause: *cause,
                    epoch,
                    at_ns,
                };
                blocking(&self.store, move |store| store.record_cloud_env_end(end))
                    .await
                    .map(|recorded| match recorded {
                        Ok(_) => Recorded::Committed,
                        Err(EnvEndRefusal::StaleEpoch) => Recorded::StaleEpoch,
                        Err(_) => Recorded::Refused,
                    })
            }
            Write::Outcome { op, result } => {
                let (key, outcome) = (key(op), result.outcome());
                blocking(&self.store, move |store| {
                    store.record_cloud_start_outcome(key, outcome, at_ns)
                })
                .await
                .map(|recorded| match recorded {
                    Ok(_) => Recorded::Committed,
                    Err(_) => Recorded::Refused,
                })
            }
            Write::WakeAbsent(op) => {
                let key = key(op);
                blocking(&self.store, move |store| {
                    store.record_cloud_wake_absent(key, epoch, at_ns)
                })
                .await
                .map(|recorded| match recorded {
                    Ok(_) => Recorded::Committed,
                    Err(WakeAbsentRefusal::StaleEpoch) => Recorded::StaleEpoch,
                    Err(_) => Recorded::Refused,
                })
            }
        }
    }

    fn committed(&mut self, held: Held, events: &mut Vec<Event>) {
        let Held {
            thread,
            incarnation,
            env,
            write,
        } = held;
        let cause = match write {
            Write::End(cause) => {
                events.push(not_running(&env));
                cause
            }
            Write::WakeAbsent(op) => {
                events.push(Event::StartOutcome {
                    op,
                    evidence: Evidence::ProvenNoOp,
                });
                events.push(not_running(&env));
                EndCause::NotFound
            }
            Write::Outcome { op, result } => {
                let created = op.kind == StartKind::Create;
                events.push(Event::StartOutcome {
                    op,
                    evidence: result.evidence(),
                });
                let key = (thread, incarnation);
                let Some(entry) = self.owned.incarnations.get_mut(&key) else {
                    return;
                };
                if created {
                    let shown = Ownership::of_create(Some(result.outcome()));
                    entry.state = entry.state.with(shown);
                    entry.created = entry.created.with(shown);
                }
                if matches!(result, OpResult::Effect { state } if state != EnvState::Asleep) {
                    let attribution = entry
                        .project
                        .clone()
                        .map_or(Attribution::Uncertain, Attribution::Project);
                    events.push(Event::Running {
                        key: RunKey::Env(env),
                        attribution,
                    });
                }
                if let OpResult::Effect { state } = result {
                    self.used(&key, state);
                }
                return;
            }
        };
        let evidence = Ownership::Ended(EndedBy::EndRecorded(cause));
        self.retire(&thread, incarnation, evidence);
    }

    fn refused(&mut self, held: Held, events: &mut Vec<Event>) {
        // The environment was found absent, whatever the ledger says. A start stays counted.
        if !matches!(held.write, Write::Outcome { .. }) {
            events.push(not_running(&held.env));
        }
        self.quarantine(held.thread, held.incarnation, held.env);
    }

    /// The ledger refused a write about the environment for good: nothing more is sent to it.
    fn quarantine(&mut self, thread: ThreadKey, incarnation: u32, env: EnvKey) {
        let key = (thread, incarnation);
        if let Some(entry) = self.owned.incarnations.get_mut(&key) {
            entry.state = entry.state.with(Ownership::Quarantined);
        }
        self.untrack(&key);
        self.conditions.push(Condition::WriteRefused {
            thread: key.0,
            incarnation,
            env,
        });
    }

    /// Adds the evidence that a lane is done with an environment and closes its sessions.
    /// What waits for this incarnation is withdrawn when its ownership ended; a close is
    /// applied to the cap instead. The caller passes over the queue afterwards.
    fn retire(&mut self, thread: &ThreadKey, incarnation: u32, evidence: Ownership) {
        let key = (thread.clone(), incarnation);
        if let Some(entry) = self.owned.incarnations.get_mut(&key) {
            entry.state = entry.state.with(evidence);
            if matches!(evidence, Ownership::Ended(_)) {
                self.withdraw_incarnation(thread, incarnation, ControlRefusal::Ended);
            }
            self.untrack(&key);
            self.close_sessions(key.0, incarnation);
        }
    }

    /// Answers what waits for this incarnation of the lane, and releases the slot granted
    /// to it and not yet used. What waits for another incarnation is left alone.
    fn withdraw_incarnation(
        &mut self,
        thread: &ThreadKey,
        incarnation: u32,
        refusal: ControlRefusal,
    ) {
        let mut tickets = self.tickets_of(thread);
        tickets.retain(|ticket| self.waiting[ticket].aims_at(incarnation));
        for &ticket in &tickets {
            // False once the cap granted it: `revoke_grants` answers those.
            if self.book.cancel(ticket)
                && let Some(start) = self.waiting.remove(&ticket)
            {
                start.reply.refuse(refusal);
            }
        }
        self.revoke_grants(&tickets, refusal);
    }

    fn tickets_of(&self, thread: &ThreadKey) -> Vec<TicketId> {
        self.waiting
            .iter()
            .filter(|(_, start)| start.thread == *thread)
            .map(|(ticket, _)| *ticket)
            .collect()
    }

    /// Releases the slots granted to these requests and not yet used.
    fn revoke_grants(&mut self, tickets: &[TicketId], refusal: ControlRefusal) {
        let mut revoked = Vec::new();
        self.outbox.retain(|decision| match *decision {
            Decision::Granted {
                ticket,
                reservation,
            } if tickets.contains(&ticket) => {
                revoked.push((ticket, reservation));
                false
            }
            _ => true,
        });
        for (ticket, reservation) in revoked {
            self.release(reservation);
            if let Some(start) = self.waiting.remove(&ticket) {
                start.reply.refuse(refusal);
            }
        }
    }

    /// Retires the incarnations of closed lanes. One batch for all of them: closes are never
    /// cleared, and each batch copies the whole book.
    fn retire_closed(&mut self, threads: Vec<ThreadKey>) {
        for thread in &threads {
            self.note_close(thread);
            let incarnations: Vec<u32> = self
                .owned
                .incarnations
                .range((thread.clone(), 0)..=(thread.clone(), u32::MAX))
                .map(|((_, incarnation), _)| *incarnation)
                .collect();
            for incarnation in incarnations {
                self.retire(thread, incarnation, Ownership::Closed);
            }
        }
        if !threads.is_empty() {
            let closed = threads
                .iter()
                .cloned()
                .map(|thread| Event::ThreadClosed { thread });
            self.apply(closed.collect());
            for thread in &threads {
                let tickets = self.tickets_of(thread);
                self.revoke_grants(&tickets, ControlRefusal::Closed);
            }
        }
    }

    /// Once per incarnation, and only for an environment of this actor's provider.
    fn close_sessions(&mut self, thread: ThreadKey, incarnation: u32) {
        let key = (thread, incarnation);
        let Some(entry) = self.owned.incarnations.get(&key) else {
            return;
        };
        if entry.env.provider == self.kind && !self.retired.contains(&key) {
            self.retire
                .close(&EnvironmentId::new(entry.env.name.as_str()), incarnation);
            self.retired.insert(key);
        }
    }

    /// Whether this process closed the sessions that reach this incarnation.
    fn sessions_closed(&self, env: &EnvKey, incarnation: u32) -> bool {
        let id = EnvironmentId::new(env.name.as_str());
        self.retire.closed(&id, incarnation)
    }

    fn apply(&mut self, events: Vec<Event>) {
        match self.book.apply(events, &*self.limits) {
            Ok(decisions) => self.outbox.extend(decisions),
            // A start is recorded under its own reservation and resolved once; nothing else
            // the actor applies is refused.
            Err(error) => debug_assert!(false, "{error}"),
        }
    }

    async fn storage_failed(&mut self, error: &StorageError) -> ControlRefusal {
        if matches!(error, StorageError::WriterClosed) {
            self.halt(HaltCause::StorageClosed).await;
            ControlRefusal::Halted(HaltCause::StorageClosed)
        } else {
            ControlRefusal::Storage
        }
    }

    async fn halt(&mut self, cause: HaltCause) {
        self.gate = Gate::Halted(cause);
        self.abandon(ControlRefusal::Halted(cause)).await;
    }

    /// Ends every provider call and withdraws what waits or holds a slot. No answer that
    /// arrives from now on is used, nothing is recorded and nothing more is sent. The one
    /// exception is what an actor that stops without a halt saves of its use records
    /// afterwards.
    async fn abandon(&mut self, refusal: ControlRefusal) {
        self.tasks.shutdown().await;
        // Nothing is recorded about a destroy whose answer was not read.
        for flight in std::mem::take(&mut self.destroys).into_values() {
            flight.abandon();
        }
        for sleep in std::mem::take(&mut self.sleeps).into_values() {
            if let Some(reply) = sleep.reply {
                let _ = reply.send(Ok(OpResult::Unknown));
            }
        }
        self.abandon_probes();
        for flight in std::mem::take(&mut self.starts).into_values() {
            flight.abandon();
        }
        if let Some(flight) = self.list.take() {
            for reply in flight.waiting {
                let _ = reply.send(Err(refusal));
            }
        }
        // Grants are not resumed; the other decisions keep their own reason.
        for decision in std::mem::take(&mut self.outbox) {
            let (ticket, reason) = match decision {
                Decision::Granted { ticket, .. } => (ticket, refusal),
                Decision::Refused { ticket, reason } => (ticket, cap_refusal(reason)),
                Decision::Cancelled { ticket } => (ticket, ControlRefusal::Closed),
            };
            if let Some(start) = self.waiting.remove(&ticket) {
                start.reply.refuse(reason);
            }
        }
        for (ticket, start) in std::mem::take(&mut self.waiting) {
            self.book.cancel(ticket);
            start.reply.refuse(refusal);
        }
        // Nothing waits any more, so these releases grant nothing.
        for reservation in self.book.snapshot().reservations.into_keys() {
            self.release(reservation);
        }
        self.pending.clear();
        self.marked.clear();
        self.held_destroys.clear();
        self.auto.clear();
        self.observation = None;
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    fn open_gate(&self) -> Result<(), ControlRefusal> {
        match self.gate {
            Gate::Open => Ok(()),
            Gate::AwaitingList => Err(ControlRefusal::NotReady),
            Gate::Halted(cause) => Err(ControlRefusal::Halted(cause)),
        }
    }

    /// The environments with a call in flight or a write held back.
    fn busy(&self) -> BTreeSet<EnvKey> {
        let sleeping = self.sleeps.values().map(|sleep| &sleep.env);
        let starting = self.starts.values().map(|flight| &flight.start.env);
        let held = self.pending.iter().map(|held| &held.env);
        let destroying = self.destroys.values().map(|flight| &flight.env);
        let held_destroys = self.held_destroys.iter().map(|held| &held.env);
        sleeping
            .chain(starting)
            .chain(held)
            .chain(destroying)
            .chain(held_destroys)
            .cloned()
            .collect()
    }

    fn snapshot(&self) -> ControlSnapshot {
        let mut conditions = self.owned.conditions.clone();
        conditions.extend(self.conditions.iter().cloned());
        conditions.extend(self.pending.iter().map(|held| Condition::PendingWrite {
            thread: held.thread.clone(),
            incarnation: held.incarnation,
            env: held.env.clone(),
        }));
        conditions.extend(self.destroy_conditions());
        conditions.extend(self.closed_session_conditions());
        conditions.extend(self.idle_conditions());
        ControlSnapshot {
            gate: self.gate,
            cap: self.book.snapshot(),
            owned: self.owned.clone(),
            unattributed: self.unattributed.clone(),
            conditions,
            issues: self.issues.clone(),
            observation: self.observation.clone(),
        }
    }

    /// Withdraws the queued requests whose caller is gone: one of them would keep its place
    /// and hold up those behind it. A granted one is left to `resume`.
    fn withdraw_abandoned(&mut self) {
        let abandoned: Vec<TicketId> = self
            .waiting
            .iter()
            .filter(|(_, start)| start.reply.is_closed())
            .map(|(ticket, _)| *ticket)
            .collect();
        let mut withdrawn = false;
        for ticket in abandoned {
            if self.book.cancel(ticket) {
                self.waiting.remove(&ticket);
                withdrawn = true;
            }
        }
        if withdrawn {
            let decisions = self.book.reevaluate(&*self.limits);
            self.outbox.extend(decisions);
        }
    }

    /// Delivers the decisions of the cap and sends the destroys that are due, until neither
    /// changes anything.
    async fn advance(&mut self) {
        self.save_marked().await;
        loop {
            self.settle().await;
            if !self.destroy_closed(false).await {
                break;
            }
        }
    }

    /// Delivers every decision of the cap. Runs around each step.
    async fn settle(&mut self) {
        self.withdraw_abandoned();
        while let Some(decision) = self.outbox.pop_front() {
            match decision {
                Decision::Granted {
                    ticket,
                    reservation,
                } => match self.waiting.remove(&ticket) {
                    Some(start) => self.resume(start, reservation).await,
                    None => self.release(reservation),
                },
                Decision::Refused { ticket, reason } => {
                    if let Some(start) = self.waiting.remove(&ticket) {
                        start.reply.refuse(cap_refusal(reason));
                    }
                }
                Decision::Cancelled { ticket } => {
                    if let Some(start) = self.waiting.remove(&ticket) {
                        start.reply.refuse(ControlRefusal::Closed);
                    }
                }
            }
        }
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// The actor owns exactly what the cap holds a ticket or a reservation for.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        let cap = self.book.snapshot();
        let tickets: BTreeSet<TicketId> = cap.tickets.iter().map(|(ticket, _)| *ticket).collect();
        assert_eq!(tickets, self.waiting.keys().copied().collect());
        let held: BTreeSet<ReservationId> = self
            .starts
            .values()
            .map(|flight| flight.reservation)
            .collect();
        assert_eq!(cap.reservations.into_keys().collect::<BTreeSet<_>>(), held);
        assert!(self.outbox.is_empty());
        assert_eq!(
            self.tasks.len(),
            self.sleeps.len()
                + self.starts.len()
                + self.destroys.len()
                + self.probes.len()
                + usize::from(self.list.is_some())
        );
    }
}

/// Runs one storage call off the runtime's workers.
async fn blocking<T: Send + 'static>(
    store: &StorageHandle,
    call: impl FnOnce(&StorageHandle) -> Result<T, StorageError> + Send + 'static,
) -> Result<T, StorageError> {
    let store = store.clone();
    match task::spawn_blocking(move || call(&store)).await {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        // Only a runtime that is shutting down cancels it.
        Err(_) => Err(StorageError::WriterClosed),
    }
}

fn restore_halt(error: &StorageError) -> HaltCause {
    if matches!(error, StorageError::WriterClosed) {
        HaltCause::StorageClosed
    } else {
        HaltCause::Storage
    }
}

/// The thread of a binding whose lane was closed.
fn closed_lane(binding: &CloudBindingRead) -> Option<ThreadKey> {
    match binding {
        CloudBindingRead::Bound(binding) if binding.destroy.is_some() => {
            Some(ThreadKey(binding.thread_id.clone()))
        }
        CloudBindingRead::Bound(_) | CloudBindingRead::Unreadable { .. } => None,
    }
}

fn cap_refusal(refusal: Refusal) -> ControlRefusal {
    match refusal {
        Refusal::AtCap => ControlRefusal::AtCap,
        Refusal::SettingsUnavailable => ControlRefusal::SettingsUnavailable,
        Refusal::Duplicate => ControlRefusal::Duplicate,
    }
}

fn not_running(env: &EnvKey) -> Event {
    Event::NotRunning {
        key: RunKey::Env(env.clone()),
    }
}

fn provider_tag(kind: CloudProviderKind) -> ProviderTag {
    match kind {
        CloudProviderKind::Fly => ProviderTag::Fly,
        CloudProviderKind::Local => ProviderTag::Local,
    }
}
