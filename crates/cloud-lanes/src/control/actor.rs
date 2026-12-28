//! The single owner of one provider's cloud environments (ADR 0056).
//!
//! One task holds the cap, the ownership table, the writes held back and the operations in
//! flight; [`CloudControl`] only sends it messages, so none of that is shared. Storage calls
//! run on the blocking pool and are awaited in place, so the task handles nothing else
//! meanwhile. Provider calls are tasks of a [`JoinSet`] the actor owns.
//!
//! It restores the ledger and applies one complete list before it sends any change. Nothing
//! here creates or wakes an environment yet, so no request reaches the queue of the cap and
//! no slot is reserved.
//!
//! # Caller contract
//! Two actors of one database must not run at once: the storage fences only the writes of an
//! earlier restore epoch. Await [`CloudControl::stop`] before spawning the next one.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cloud::{CloudError, CloudProvider, EnvironmentId, EnvironmentInfo};
use config::CloudProviderKind;
use storage::cloud_ledger::{
    CloudBindingRead, EndCause, EnvEndRefusal, Epoch, LedgerNames, NewEnvEnd, ProviderTag,
};
use storage::{StorageError, StorageHandle};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{self, JoinError, JoinSet};

use super::classify::sleep_result;
use super::observe::{ListContext, plan_list};
use super::ownership::{EndedBy, Ownership, OwnershipTable, derive};
use super::{Condition, NoOpCause, OpResult};
use crate::cap::{
    CapBook, CapLimits, CapSnapshot, Decision, EnvKey, Event, ObligationId, RunKey, ThreadKey,
    WaiveError, WaiveReport,
};
use crate::ledger::{HumanWaiver, LedgerIssue, apply_restore, plan_restore, record_waiver};

/// Ends the sessions that reach one environment.
pub trait SessionRetire: Send + Sync {
    /// Called on the actor: it must not block.
    fn close(&self, env: &EnvironmentId, incarnation: u32);
}

/// What one actor works on.
pub struct ControlDeps {
    pub store: StorageHandle,
    pub provider: Arc<dyn CloudProvider>,
    pub limits: Box<dyn CapLimits + Send>,
    pub retire: Arc<dyn SessionRetire>,
    /// The number of requests that may wait for the actor.
    pub mailbox: usize,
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

/// Why a request was not carried out. Nothing was sent for it.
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
    Waive(WaiveError),
    Storage,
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
}

type Reply<T> = oneshot::Sender<Result<T, ControlRefusal>>;

enum Message {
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
    Snapshot {
        reply: Reply<ControlSnapshot>,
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
}

impl CloudControl {
    /// Starts the actor on the current Tokio runtime. It stops when every handle is gone.
    #[must_use]
    pub fn spawn(deps: ControlDeps) -> Self {
        let (mailbox, requests) = mpsc::channel(deps.mailbox.max(1));
        let (stop, stopping) = watch::channel(false);
        let (finished, done) = watch::channel(false);
        let kind = deps.provider.kind();
        let actor = Actor {
            store: deps.store,
            provider: deps.provider,
            kind,
            limits: deps.limits,
            retire: deps.retire,
            stop: stopping.clone(),
            book: CapBook::new(),
            epoch: Epoch(0),
            gate: Gate::AwaitingList,
            owned: OwnershipTable::default(),
            names: LedgerNames::default(),
            issues: Vec::new(),
            conditions: Vec::new(),
            unattributed: Vec::new(),
            retired: BTreeSet::new(),
            pending: VecDeque::new(),
            seq: 0,
            changed: BTreeMap::new(),
            outbox: Vec::new(),
            tasks: JoinSet::new(),
            sleeps: BTreeMap::new(),
            list: None,
        };
        tokio::spawn(actor.run(requests, stopping, finished));
        Self {
            mailbox,
            stop,
            done,
        }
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

    /// Retries the writes held back, reads the closes of lanes and applies one list. A failed
    /// list is shown as [`Condition::ListFailed`].
    ///
    /// # Errors
    /// The actor is halted or stopped, or the bindings cannot be read.
    pub async fn reconcile(&self) -> Result<(), ControlRefusal> {
        self.call(|reply| Message::Reconcile { reply }).await
    }

    /// # Errors
    /// The mailbox is full or the actor is stopped.
    pub async fn snapshot(&self) -> Result<ControlSnapshot, ControlRefusal> {
        self.call(|reply| Message::Snapshot { reply }).await
    }

    /// Stops the actor and returns once its provider calls have ended. A call that was in
    /// flight is answered as unknown and nothing is recorded about it.
    pub async fn stop(&self) {
        self.stop.send_replace(true);
        // An actor that is gone already dropped the sender.
        let _ = self.done.clone().wait_for(|done| *done).await;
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
    Sleep(Result<(), CloudError>),
    List(Result<Vec<EnvironmentInfo>, CloudError>),
}

struct Sleep {
    thread: ThreadKey,
    incarnation: u32,
    env: EnvKey,
    reply: Reply<OpResult>,
}

struct ListFlight {
    task: task::Id,
    seq: u64,
    waiting: Vec<Reply<()>>,
}

/// An end of ownership to record. The environment stays counted until it is recorded.
struct PendingEnd {
    thread: ThreadKey,
    incarnation: u32,
    env: EnvKey,
    cause: EndCause,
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
    issues: Vec<LedgerIssue>,
    /// Those that arose while running; the writes held back are shown from `pending`.
    conditions: Vec<Condition>,
    unattributed: Vec<RunKey>,
    /// The incarnations whose sessions were closed.
    retired: BTreeSet<(ThreadKey, u32)>,
    pending: VecDeque<PendingEnd>,
    /// The number of lists sent.
    seq: u64,
    /// The number of the latest list already sent when an environment last changed.
    changed: BTreeMap<EnvKey, u64>,
    /// The decisions of the cap that are still to be delivered.
    outbox: Vec<Decision>,
    tasks: JoinSet<Answer>,
    sleeps: BTreeMap<task::Id, Sleep>,
    list: Option<ListFlight>,
}

impl Actor {
    async fn run(
        mut self,
        mut requests: mpsc::Receiver<Message>,
        mut stop: watch::Receiver<bool>,
        finished: watch::Sender<bool>,
    ) {
        self.restore().await;
        self.settle();
        loop {
            tokio::select! {
                biased;
                // Also when every handle is gone.
                _ = async { stop.wait_for(|stop| *stop).await.is_ok() } => break,
                Some(joined) = self.tasks.join_next_with_id() => self.joined(joined).await,
                request = requests.recv() => match request {
                    Some(request) => self.handle(request).await,
                    None => break,
                },
            }
            self.settle();
        }
        requests.close();
        self.abandon(ControlRefusal::Stopped).await;
        // The queued requests learn of the stop from their dropped replies.
        drop(requests);
        drop(self);
        finished.send_replace(true);
    }

    async fn restore(&mut self) {
        let at_ns = now_ns();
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
        self.owned = derive(self.kind, &restore.ledger, &bindings, &records);
        self.names = records.names;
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
        self.send_list(None);
    }

    async fn handle(&mut self, request: Message) {
        match request {
            Message::Sleep { thread_id, reply } => self.sleep(thread_id, reply).await,
            Message::Waive { by, id, reply } => {
                let waived = self.waive(by, id).await;
                let _ = reply.send(waived);
            }
            Message::Reconcile { reply } => self.reconcile(reply).await,
            Message::Snapshot { reply } => {
                let _ = reply.send(Ok(self.snapshot()));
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
        } else if let Some(sleep) = self.sleeps.remove(&task) {
            let answer = match answer {
                Some(Answer::Sleep(answer)) => Some(answer),
                _ => None,
            };
            self.slept(sleep, answer).await;
        }
    }

    async fn sleep(&mut self, thread_id: String, reply: Reply<OpResult>) {
        let (thread, incarnation, env) = match self.sleep_target(thread_id).await {
            Ok(target) => target,
            Err(refusal) => {
                let _ = reply.send(Err(refusal));
                return;
            }
        };
        // The stop may have arrived while the binding was read.
        if *self.stop.borrow() {
            let _ = reply.send(Err(ControlRefusal::Stopped));
            return;
        }
        self.changed.insert(env.clone(), self.seq);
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
    ) -> Result<(ThreadKey, u32, EnvKey), ControlRefusal> {
        self.open_gate()?;
        let thread = ThreadKey(thread_id.clone());
        let binding = blocking(&self.store, move |store| store.cloud_binding(thread_id)).await;
        let binding = match binding {
            Ok(None) => return Err(ControlRefusal::NotCloud),
            Ok(Some(CloudBindingRead::Unreadable { .. })) => {
                return Err(ControlRefusal::Quarantined);
            }
            Ok(Some(CloudBindingRead::Bound(binding))) => binding,
            Err(error) => return Err(self.storage_failed(&error).await),
        };
        if binding.provider != provider_tag(self.kind) {
            return Err(ControlRefusal::OtherProvider);
        }
        if binding.destroy.is_some() {
            self.retire_closed(vec![thread]);
            return Err(ControlRefusal::Closed);
        }
        if self.owned.quarantined_threads.contains(&thread) {
            return Err(ControlRefusal::Quarantined);
        }
        let ((_, incarnation), entry) = self
            .owned
            .incarnations
            .range((thread.clone(), 0)..=(thread.clone(), u32::MAX))
            .next_back()
            .ok_or(ControlRefusal::NotOpened)?;
        if self.busy().contains(&entry.env) {
            return Err(ControlRefusal::Busy);
        }
        match entry.state {
            Ownership::Owned => Ok((thread, *incarnation, entry.env.clone())),
            Ownership::OtherProvider => Err(ControlRefusal::OtherProvider),
            Ownership::Ended(_) => Err(ControlRefusal::Ended),
            // A later incarnation is the last one, so it is never the superseded one.
            Ownership::Quarantined | Ownership::Superseded => Err(ControlRefusal::Quarantined),
            Ownership::Closed => Err(ControlRefusal::Closed),
            Ownership::Unproven => Err(ControlRefusal::OwnershipUnproven),
            Ownership::Unestablished => Err(ControlRefusal::NotOpened),
        }
    }

    async fn slept(&mut self, sleep: Sleep, answer: Option<Result<(), CloudError>>) {
        let result = answer.map_or(OpResult::Unknown, |answer| {
            sleep_result(answer.as_ref().map(|&()| ()))
        });
        self.changed.insert(sleep.env.clone(), self.seq);
        match result {
            OpResult::Effect { .. } => self.apply(vec![not_running(&sleep.env)]),
            OpResult::NoOp(NoOpCause::Absent) => {
                self.end(PendingEnd {
                    thread: sleep.thread,
                    incarnation: sleep.incarnation,
                    env: sleep.env,
                    cause: EndCause::NotFound,
                })
                .await;
            }
            OpResult::NoOp(_) | OpResult::Unknown => {}
        }
        let _ = sleep.reply.send(Ok(result));
    }

    async fn waive(
        &mut self,
        by: HumanWaiver,
        id: ObligationId,
    ) -> Result<WaiveReport, ControlRefusal> {
        self.open_gate()?;
        let (at_ns, target) = (now_ns(), id.clone());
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
        for end in std::mem::take(&mut self.pending) {
            self.end(end).await;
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
        let closed = bindings.into_iter().filter_map(|binding| match binding {
            CloudBindingRead::Bound(binding) if binding.destroy.is_some() => {
                Some(ThreadKey(binding.thread_id))
            }
            CloudBindingRead::Bound(_) | CloudBindingRead::Unreadable { .. } => None,
        });
        self.retire_closed(closed.collect());
        self.send_list(Some(reply));
    }

    /// Sends one list, or waits for the one in flight: there is never a second one.
    fn send_list(&mut self, reply: Option<Reply<()>>) {
        if let Some(flight) = &mut self.list {
            flight.waiting.extend(reply);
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
        for ended in plan.ended {
            // Applied only once the end is recorded.
            let held = not_running(&ended.env);
            events.retain(|event| *event != held);
            self.end(PendingEnd {
                thread: ended.thread,
                incarnation: ended.incarnation,
                env: ended.env,
                cause: EndCause::Absent,
            })
            .await;
            if matches!(self.gate, Gate::Halted(_)) {
                return;
            }
        }
        self.apply(events);
        self.gate = Gate::Open;
    }

    /// Records the end of an ownership and only then stops counting the environment. A write
    /// the storage fails is held back; one the ledger refuses quarantines the environment.
    async fn end(&mut self, end: PendingEnd) {
        let record = NewEnvEnd {
            thread_id: end.thread.0.clone(),
            incarnation: end.incarnation,
            cause: end.cause,
            epoch: self.epoch,
            at_ns: now_ns(),
        };
        let recorded = blocking(&self.store, move |store| store.record_cloud_env_end(record)).await;
        match recorded {
            Ok(Ok(_)) => {
                self.changed.insert(end.env.clone(), self.seq);
                self.apply(vec![not_running(&end.env)]);
                self.retire(
                    &end.thread,
                    end.incarnation,
                    Ownership::Ended(EndedBy::EndRecorded(end.cause)),
                );
            }
            Ok(Err(EnvEndRefusal::StaleEpoch)) => self.halt(HaltCause::StaleEpoch).await,
            Ok(Err(_)) => {
                self.changed.insert(end.env.clone(), self.seq);
                // The environment was found absent, whatever the ledger says.
                self.apply(vec![not_running(&end.env)]);
                if let Some(entry) = self
                    .owned
                    .incarnations
                    .get_mut(&(end.thread.clone(), end.incarnation))
                {
                    entry.state = entry.state.with(Ownership::Quarantined);
                }
                self.conditions.push(Condition::WriteRefused {
                    thread: end.thread,
                    incarnation: end.incarnation,
                    env: end.env,
                });
            }
            Err(StorageError::WriterClosed) => self.halt(HaltCause::StorageClosed).await,
            Err(_) => self.pending.push_back(end),
        }
    }

    /// Adds the evidence that a lane is done with an environment and closes its sessions.
    fn retire(&mut self, thread: &ThreadKey, incarnation: u32, evidence: Ownership) {
        let key = (thread.clone(), incarnation);
        if let Some(entry) = self.owned.incarnations.get_mut(&key) {
            entry.state = entry.state.with(evidence);
            self.close_sessions(key.0, incarnation);
        }
    }

    /// Retires the incarnations of closed lanes. One batch for all of them: closes are never
    /// cleared, and each batch copies the whole book.
    fn retire_closed(&mut self, threads: Vec<ThreadKey>) {
        for thread in &threads {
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
                .into_iter()
                .map(|thread| Event::ThreadClosed { thread });
            self.apply(closed.collect());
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

    fn apply(&mut self, events: Vec<Event>) {
        match self.book.apply(events, &*self.limits) {
            Ok(decisions) => self.outbox.extend(decisions),
            // No running, not-running or thread-closed event is refused.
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

    /// Ends every provider call and drops what was waiting. No answer that arrives from now on
    /// is used and nothing is recorded.
    async fn abandon(&mut self, refusal: ControlRefusal) {
        self.tasks.shutdown().await;
        for sleep in std::mem::take(&mut self.sleeps).into_values() {
            let _ = sleep.reply.send(Ok(OpResult::Unknown));
        }
        if let Some(flight) = self.list.take() {
            for reply in flight.waiting {
                let _ = reply.send(Err(refusal));
            }
        }
        self.pending.clear();
        self.settle();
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
        let held = self.pending.iter().map(|end| &end.env);
        sleeping.chain(held).cloned().collect()
    }

    fn snapshot(&self) -> ControlSnapshot {
        let mut conditions = self.owned.conditions.clone();
        conditions.extend(self.conditions.iter().cloned());
        conditions.extend(self.pending.iter().map(|end| Condition::PendingWrite {
            thread: end.thread.clone(),
            incarnation: end.incarnation,
            env: end.env.clone(),
        }));
        ControlSnapshot {
            gate: self.gate,
            cap: self.book.snapshot(),
            owned: self.owned.clone(),
            unattributed: self.unattributed.clone(),
            conditions,
            issues: self.issues.clone(),
        }
    }

    /// Runs after each step. No request reaches the queue of the cap before open and wake
    /// exist, so there is no decision to deliver and no ticket or reservation to own.
    fn settle(&mut self) {
        debug_assert!(self.outbox.is_empty(), "{:?}", self.outbox);
        self.outbox.clear();
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        let cap = self.book.snapshot();
        assert!(cap.tickets.is_empty() && cap.reservations.is_empty());
        assert_eq!(
            self.tasks.len(),
            self.sleeps.len() + usize::from(self.list.is_some())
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

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok())
        .unwrap_or_default()
}
