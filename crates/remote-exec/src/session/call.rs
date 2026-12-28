//! One dispatched call, from its lease to what is reported about it.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, TryAcquireError, oneshot, watch};
use tokio::time::Instant;

use crate::protocol::{CoreFrame, MAX_ID_TEXT, encode};

use super::ProbeEvent;
use super::conn::{CallReply, Session};
use super::outcome::{
    DeathCause, Disposition, NotSent, Refusal, RemoteOutcome, UnknownReason, from_result,
    from_state,
};
use super::pool::{
    Admission, CALL_HORIZON, CallInfo, ConnectFailure, HandoffBatch, Kind, Link, Mode, Removed,
    SessionError, SessionPool, Stage, Ticket, not_sent_after, retired_reason, retirement,
};
use super::seam::{
    CloseReason, CloudTarget, DispatchEntry, DispatchJournal, HandoffReason, SessionKey,
    UnconfirmedCause,
};

/// A tool call to run in an environment.
#[derive(Debug, Clone)]
pub struct RemoteCall {
    pub tool: String,
    pub args: Value,
    pub run_id: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
}

/// A dispatched call. Dropping it asks for a cancel and nothing else: the pool goes on
/// until the call is settled or handed off.
#[derive(Debug)]
pub struct PendingCall {
    record_id: String,
    cancel: watch::Sender<bool>,
    outcome: Option<oneshot::Receiver<RemoteOutcome>>,
    done: Option<RemoteOutcome>,
}

impl PendingCall {
    /// The id the call has in the environment's ledger.
    #[must_use]
    pub fn record_id(&self) -> &str {
        &self.record_id
    }

    /// Before the call is written it is not written; after that the executor that got it is
    /// asked to stop it.
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }

    /// Cancel-safe.
    pub async fn outcome(&mut self) -> RemoteOutcome {
        if let Some(receiver) = &mut self.outcome {
            // A task that went away proves nothing about the call.
            let outcome = receiver.await.unwrap_or(RemoteOutcome::Unknown {
                reason: UnknownReason::Closed,
                observed: None,
                settled: false,
            });
            self.outcome = None;
            self.done = Some(outcome);
        }
        self.done.clone().unwrap_or(RemoteOutcome::Unknown {
            reason: UnknownReason::Closed,
            observed: None,
            settled: false,
        })
    }
}

impl Drop for PendingCall {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Resolves once a cancel is asked for.
async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|cancel| *cancel).await.is_err() {
        std::future::pending::<()>().await;
    }
}

impl SessionPool {
    /// Runs `call` on the target's environment. The call frame is written at most once.
    pub fn dispatch(self: &Arc<Self>, target: &CloudTarget, call: RemoteCall) -> PendingCall {
        self.start(target, call, None)
    }

    /// [`Self::dispatch`], with the call noted in `journal` first. The journal is asked
    /// after the call holds its lease and before it waits for the environment's permit, and
    /// nothing is written unless it answers `Ok`. A call without a `call_id` is refused:
    /// its entry could not be asked about.
    pub fn dispatch_recorded(
        self: &Arc<Self>,
        target: &CloudTarget,
        call: RemoteCall,
        journal: Arc<dyn DispatchJournal>,
    ) -> PendingCall {
        self.start(target, call, Some(journal))
    }

    fn start(
        self: &Arc<Self>,
        target: &CloudTarget,
        call: RemoteCall,
        journal: Option<Arc<dyn DispatchJournal>>,
    ) -> PendingCall {
        let record_id = uuid::Uuid::new_v4().to_string();
        let (cancel, listener) = watch::channel(false);
        let (report, outcome) = oneshot::channel();
        let pending = PendingCall {
            record_id: record_id.clone(),
            cancel,
            outcome: Some(outcome),
            done: None,
        };
        let parent_call_id = call.parent_call_id;
        let ids = [
            Some(&call.run_id),
            Some(&call.call_id),
            parent_call_id.as_ref(),
        ];
        let unrecordable = journal.is_some() && call.call_id.is_empty();
        if unrecordable || ids.into_iter().flatten().any(|id| id.len() > MAX_ID_TEXT) {
            let _ = report.send(RemoteOutcome::NotSent(NotSent::InvalidRequest));
            return pending;
        }
        let info = CallInfo {
            record_id: record_id.clone(),
            run_id: call.run_id.clone(),
            call_id: call.call_id.clone(),
            parent_call_id: parent_call_id.clone(),
            tool: call.tool.clone(),
        };
        let frame = CoreFrame::Call {
            id: record_id,
            tool: call.tool,
            args: call.args,
            run_id: call.run_id,
            call_id: call.call_id,
            parent_call_id,
        };
        let Ok(line) = encode(&frame) else {
            let _ = report.send(RemoteOutcome::NotSent(NotSent::TooLarge));
            return pending;
        };
        let task = CallTask {
            pool: Arc::clone(self),
            info,
            line,
            cancel: listener,
            journal,
        };
        let target = target.clone();
        self.runtime.spawn(async move {
            let _ = report.send(task.run(target).await);
        });
        pending
    }
}

struct CallTask {
    pool: Arc<SessionPool>,
    info: CallInfo,
    line: Vec<u8>,
    cancel: watch::Receiver<bool>,
    journal: Option<Arc<dyn DispatchJournal>>,
}

/// A call that is in its slot.
struct Admitted {
    pool: Arc<SessionPool>,
    ticket: Ticket,
    key: SessionKey,
    record_id: String,
    parent: bool,
    retired: watch::Receiver<Option<CloseReason>>,
    cancel: watch::Receiver<bool>,
}

/// The call frame is with the writer of `session`.
struct Written {
    session: Arc<Session>,
    reply: oneshot::Receiver<CallReply>,
    deadline: Instant,
}

impl CallTask {
    async fn run(mut self, target: CloudTarget) -> RemoteOutcome {
        let lease = match self.pool.lease(&target, cancelled(&mut self.cancel)).await {
            Ok(lease) => lease,
            Err(not_sent) => return RemoteOutcome::NotSent(not_sent),
        };
        let key = lease.key().clone();
        let record_id = self.info.record_id.clone();
        let parent = self.info.parent_call_id.is_some();
        let journal = self.journal.map(|journal| {
            let entry = DispatchEntry {
                record_id: record_id.clone(),
                key: key.clone(),
                run_id: self.info.run_id.clone(),
                call_id: self.info.call_id.clone(),
                parent_call_id: self.info.parent_call_id.clone(),
                tool: self.info.tool.clone(),
            };
            (journal, entry)
        });
        let kind = Kind::Call {
            info: self.info,
            stage: Stage::Waiting,
        };
        let Admission {
            ticket,
            retired,
            permit,
        } = match self.pool.admit(lease, kind) {
            Ok(admission) => admission,
            Err((not_sent, _lease)) => return RemoteOutcome::NotSent(not_sent),
        };
        let mut call = Admitted {
            pool: self.pool,
            ticket,
            key,
            record_id,
            parent,
            retired,
            cancel: self.cancel,
        };
        if let Some((journal, entry)) = journal {
            let recorded = tokio::select! {
                biased;
                _ = retirement(&mut call.retired) => return call.gone_unsent(),
                () = cancelled(&mut call.cancel) => return call.abandon(NotSent::Cancelled),
                recorded = journal.record(&entry) => recorded,
            };
            if let Err(error) = recorded {
                return call.abandon(NotSent::Journal(error));
            }
        }
        let permit = match Arc::clone(&permit).try_acquire_owned() {
            Ok(permit) => permit,
            Err(TryAcquireError::Closed) => return call.gone_unsent(),
            Err(TryAcquireError::NoPermits) => {
                call.pool.hooks.emit(ProbeEvent::PermitWaiting);
                tokio::select! {
                    biased;
                    _ = retirement(&mut call.retired) => return call.gone_unsent(),
                    () = cancelled(&mut call.cancel) => return call.abandon(NotSent::Cancelled),
                    permit = permit.acquire_owned() => match permit {
                        Ok(permit) => permit,
                        Err(_) => return call.gone_unsent(),
                    },
                }
            }
        };
        let connected = tokio::select! {
            biased;
            _ = retirement(&mut call.retired) => return call.gone_unsent(),
            () = cancelled(&mut call.cancel) => return call.abandon(NotSent::Cancelled),
            session = call.pool.ensure_session(&call.ticket, Mode::Explicit) => session,
        };
        match connected {
            Ok(_) => {}
            // `abandon` reports the retirement if there was one, and otherwise releases the
            // entry of an attempt that ended without an answer.
            Err(SessionError::Retired | SessionError::NoAutoReconnect) => {
                return call.abandon(NotSent::ConnectionLost);
            }
            Err(SessionError::Connect(ConnectFailure::Install(detail))) => {
                return call.abandon(NotSent::Install(detail));
            }
            Err(SessionError::Connect(ConnectFailure::Connect(detail))) => {
                return call.abandon(NotSent::Connect(detail));
            }
        }
        let written = match call.write(self.line) {
            Ok(written) => written,
            Err(not_sent) => return RemoteOutcome::NotSent(not_sent),
        };
        call.pool.hooks.emit(ProbeEvent::Sent);
        call.answer(written, permit).await
    }
}

impl Admitted {
    /// The slot was retired before the call was written.
    fn gone_unsent(&self) -> RemoteOutcome {
        RemoteOutcome::NotSent(not_sent_after(retired_reason(&self.retired)))
    }

    /// The slot was retired after the call was written; the close reported the call.
    fn gone_sent(&self) -> RemoteOutcome {
        let reason = match retired_reason(&self.retired) {
            CloseReason::Replaced => UnknownReason::Retired,
            CloseReason::Closed | CloseReason::Shutdown => UnknownReason::Closed,
        };
        RemoteOutcome::Unknown {
            reason,
            observed: None,
            settled: false,
        }
    }

    /// Gives up a call that was not written.
    fn abandon(&self, why: NotSent) -> RemoteOutcome {
        if self.pool.release(&self.ticket) {
            RemoteOutcome::NotSent(why)
        } else {
            self.gone_unsent()
        }
    }

    /// Decides under the pool's lock that the call is written: from then on it may have run.
    fn write(&mut self, line: Vec<u8>) -> Result<Written, NotSent> {
        let (refused, why): (Removed, NotSent) = {
            let mut state = self.pool.lock();
            let gone = || not_sent_after(retired_reason(&self.retired));
            let inst = state
                .inst(&self.ticket.env, self.ticket.epoch)
                .ok_or_else(gone)?;
            let session = match &inst.link {
                Link::Live(session) if !session.is_dead() => Some(Arc::clone(session)),
                _ => None,
            };
            let Some(Kind::Call { stage, .. }) = inst
                .entries
                .get_mut(&self.ticket.entry)
                .map(|entry| &mut entry.kind)
            else {
                return Err(gone());
            };
            let cancelled = *self.cancel.borrow();
            // Registering fails only on a dead session, and then nothing was queued.
            let written = session.filter(|_| !cancelled).and_then(|session| {
                let reply = session
                    .register_call(&self.record_id, self.parent, line)
                    .ok()?;
                Some((session, reply))
            });
            if let Some((session, reply)) = written {
                let deadline = Instant::now() + CALL_HORIZON;
                *stage = Stage::Sent { deadline };
                return Ok(Written {
                    session,
                    reply,
                    deadline,
                });
            }
            let why = if cancelled {
                NotSent::Cancelled
            } else {
                NotSent::ConnectionLost
            };
            (inst.remove(self.ticket.entry), why)
        };
        drop(refused.finish(&self.pool));
        Err(why)
    }

    /// Waits for the one result frame, sending a cancel beside it if asked.
    async fn answer(mut self, written: Written, permit: OwnedSemaphorePermit) -> RemoteOutcome {
        let Written {
            session,
            mut reply,
            deadline,
        } = written;
        let replied = {
            let cancel = &mut self.cancel;
            let record_id = self.record_id.as_str();
            // Sends the cancel once, then stays pending: only the call's own events end it.
            let stop = async {
                cancelled(cancel).await;
                let _ = session.cancel(record_id).await;
                std::future::pending::<()>().await;
            };
            tokio::select! {
                biased;
                replied = &mut reply => Some(replied),
                _ = retirement(&mut self.retired) => return self.gone_sent(),
                () = tokio::time::sleep_until(deadline) => None,
                () = stop => None,
            }
        };
        let (outcome, disposition) = match replied {
            None => {
                session.expire_call(&self.record_id);
                expired()
            }
            Some(Ok(CallReply::Result(outcome))) => {
                self.pool.hooks.emit(ProbeEvent::ResultReceived);
                self.pool.hooks.pause(ProbeEvent::BeforeFinish).await;
                from_result(outcome)
            }
            Some(replied) => {
                let reason = match replied {
                    Ok(CallReply::Invalid) => UnknownReason::InvalidResult,
                    Ok(CallReply::Dead(cause)) => UnknownReason::Transport(cause),
                    _ => UnknownReason::Transport(DeathCause::Closed),
                };
                match self.recover(reason, deadline).await {
                    Some(recovered) => recovered,
                    None => return self.gone_sent(),
                }
            }
        };
        self.finish(outcome, disposition, permit)
    }

    /// Asks a new session once about a call whose connection was lost. Nothing of the call
    /// is sent again. `None` if the slot was retired.
    async fn recover(
        &mut self,
        reason: UnknownReason,
        deadline: Instant,
    ) -> Option<(RemoteOutcome, Disposition)> {
        let asked = async {
            let session = self
                .pool
                .ensure_session(&self.ticket, Mode::Auto)
                .await
                .ok()?;
            session.query(&self.record_id, self.parent).await.ok()
        };
        tokio::select! {
            biased;
            _ = retirement(&mut self.retired) => None,
            () = tokio::time::sleep_until(deadline) => Some(expired()),
            state = asked => Some(match state {
                Some(state) => from_state(state, reason),
                None => (
                    RemoteOutcome::Unknown { reason, observed: None, settled: false },
                    Disposition::Handoff(HandoffReason::Unreachable, UnconfirmedCause::Lost, None),
                ),
            }),
        }
    }

    /// Settles the written call in its slot. If the entry was taken out first, whoever took
    /// it owns the call and only the loss is reported.
    fn finish(
        &self,
        outcome: RemoteOutcome,
        disposition: Disposition,
        permit: OwnedSemaphorePermit,
    ) -> RemoteOutcome {
        let removed = {
            let mut state = self.pool.lock();
            let inst = state.inst(&self.ticket.env, self.ticket.epoch);
            let Some(inst) = inst.filter(|inst| inst.entries.contains_key(&self.ticket.entry))
            else {
                return self.gone_sent();
            };
            if let Disposition::Keep(cause, observed) | Disposition::Handoff(_, cause, observed) =
                disposition
                && let Some(Kind::Call { stage, .. }) = inst
                    .entries
                    .get_mut(&self.ticket.entry)
                    .map(|entry| &mut entry.kind)
                && let Stage::Sent { deadline } = *stage
            {
                *stage = Stage::Unconfirmed {
                    cause,
                    observed,
                    deadline,
                };
            }
            match disposition {
                Disposition::Keep(..) => {
                    self.pool.watch(&self.ticket.env, inst);
                    None
                }
                Disposition::Release | Disposition::Handoff(..) => {
                    Some(inst.remove(self.ticket.entry))
                }
            }
        };
        drop(permit);
        let entry = removed.and_then(|removed| removed.finish(&self.pool));
        if let Disposition::Handoff(reason, ..) = disposition {
            let mut batch = HandoffBatch::default();
            if let Some(entry) = entry {
                batch.push(entry);
            }
            batch.send(&self.pool, &self.ticket.env, reason);
        } else {
            drop(entry);
        }
        if let RemoteOutcome::NotStarted(Refusal::Blocked(notice)) = &outcome {
            self.pool.observer.blocked(&self.key, notice);
        }
        outcome
    }
}

/// The horizon passed. It proves nothing about the call.
fn expired() -> (RemoteOutcome, Disposition) {
    (
        RemoteOutcome::Unknown {
            reason: UnknownReason::Expired,
            observed: None,
            settled: false,
        },
        Disposition::Handoff(HandoffReason::Expired, UnconfirmedCause::InFlight, None),
    )
}
