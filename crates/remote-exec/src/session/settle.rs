//! The watcher of one slot: asks about the calls whose stop is not proven until the ledger
//! says so, never will, or their horizon passes. It only asks.
//!
//! An interval between queries, not an event, drives it: the executor sends nothing when a
//! stop is proven (ADR 0056, U2, decision O4).

use std::sync::Arc;
use std::time::Duration;

use cloud::EnvironmentId;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::protocol::State;

use super::conn::Session;
use super::outcome::{Fate, fate};
use super::pool::{
    ControlError, HandoffBatch, Kind, Mode, SessionError, SessionPool, Stage, Ticket,
};
use super::seam::HandoffReason;

const SETTLE_POLL_INITIAL: Duration = Duration::from_secs(1);
const SETTLE_POLL_MAX: Duration = Duration::from_secs(30);

/// Where the watcher learns a call's state.
pub(super) trait QuerySource: Send + Sync {
    fn state(
        &self,
        id: &str,
        parent: bool,
    ) -> impl Future<Output = Result<State, ControlError>> + Send;
}

impl QuerySource for Session {
    fn state(
        &self,
        id: &str,
        parent: bool,
    ) -> impl Future<Output = Result<State, ControlError>> + Send {
        self.query(id, parent)
    }
}

/// An unconfirmed call to ask about.
struct Target {
    ticket: Ticket,
    record_id: String,
    parent: bool,
    deadline: Instant,
}

pub(super) async fn watch(
    pool: Arc<SessionPool>,
    env: EnvironmentId,
    epoch: u64,
    wake: Arc<Notify>,
) {
    let mut interval = SETTLE_POLL_INITIAL;
    let mut next = Instant::now();
    loop {
        let targets = targets(&pool, &env, epoch);
        // Every wait below ends at the first horizon.
        let Some(due) = targets.iter().map(|target| target.deadline).min() else {
            return;
        };
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(due) => {}
            () = wake.notified() => {
                interval = SETTLE_POLL_INITIAL;
                next = Instant::now();
            }
            () = async {
                tokio::time::sleep_until(next).await;
                poll(&pool, &env, epoch, &targets).await;
            } => {
                next = Instant::now() + interval;
                interval = (interval * 2).min(SETTLE_POLL_MAX);
            }
        }
    }
}

/// The unconfirmed calls of the slot, after handing off those whose horizon passed. With
/// none left the watcher is deregistered under the same lock.
fn targets(pool: &SessionPool, env: &EnvironmentId, epoch: u64) -> Vec<Target> {
    let mut targets = Vec::new();
    let mut expired = Vec::new();
    {
        let mut state = pool.lock();
        let Some(inst) = state.inst(env, epoch) else {
            return targets;
        };
        let now = Instant::now();
        let mut due = Vec::new();
        for (entry, held) in &inst.entries {
            let Kind::Call {
                info,
                stage: Stage::Unconfirmed { deadline, .. },
            } = &held.kind
            else {
                continue;
            };
            if *deadline <= now {
                due.push(*entry);
                continue;
            }
            targets.push(Target {
                ticket: Ticket {
                    env: env.clone(),
                    epoch,
                    entry: *entry,
                },
                record_id: info.record_id.clone(),
                parent: info.parent_call_id.is_some(),
                deadline: *deadline,
            });
        }
        for entry in due {
            expired.push(inst.remove(entry));
        }
        if targets.is_empty() {
            inst.watcher = None;
        }
    }
    let mut batch = HandoffBatch::default();
    for removed in expired {
        if let Some(entry) = removed.finish(pool) {
            batch.push(entry);
        }
    }
    batch.send(pool, env, HandoffReason::Expired);
    targets
}

/// One round of queries. It stops at the first one that fails: the session is gone.
async fn poll(pool: &SessionPool, env: &EnvironmentId, epoch: u64, targets: &[Target]) {
    let Some(first) = targets.first() else {
        return;
    };
    let session = match pool.ensure_session(&first.ticket, Mode::Auto).await {
        Ok(session) => session,
        Err(SessionError::Retired) => return,
        Err(SessionError::NoAutoReconnect | SessionError::Connect(_)) => {
            return unreachable(pool, env, epoch);
        }
    };
    for target in targets {
        let asked = QuerySource::state(session.as_ref(), &target.record_id, target.parent).await;
        let Ok(state) = asked else {
            return;
        };
        observe(pool, &target.ticket, &state);
    }
}

fn observe(pool: &SessionPool, ticket: &Ticket, state: &State) {
    let summary = state.summary();
    let (removed, settled) = {
        let mut locked = pool.lock();
        let Some(inst) = locked.inst(&ticket.env, ticket.epoch) else {
            return;
        };
        let Some(Kind::Call {
            stage: Stage::Unconfirmed { observed, .. },
            ..
        }) = inst
            .entries
            .get_mut(&ticket.entry)
            .map(|held| &mut held.kind)
        else {
            return;
        };
        *observed = Some(summary);
        let fate = fate(summary.state);
        if fate == Fate::Running {
            return;
        }
        (inst.remove(ticket.entry), fate == Fate::Final)
    };
    let Some(entry) = removed.finish(pool) else {
        return;
    };
    if settled {
        drop(entry);
    } else {
        let mut batch = HandoffBatch::default();
        batch.push(entry);
        batch.send(pool, &ticket.env, HandoffReason::Unsettleable);
    }
}

/// No session can be had: hands off what is unconfirmed now, and nothing else.
fn unreachable(pool: &SessionPool, env: &EnvironmentId, epoch: u64) {
    let removed: Vec<_> = {
        let mut state = pool.lock();
        let Some(inst) = state.inst(env, epoch) else {
            return;
        };
        let lost: Vec<u64> = inst
            .entries
            .iter()
            .filter(|(_, held)| {
                matches!(
                    held.kind,
                    Kind::Call {
                        stage: Stage::Unconfirmed { .. },
                        ..
                    }
                )
            })
            .map(|(entry, _)| *entry)
            .collect();
        lost.into_iter().map(|entry| inst.remove(entry)).collect()
    };
    let mut batch = HandoffBatch::default();
    for removed in removed {
        if let Some(entry) = removed.finish(pool) {
            batch.push(entry);
        }
    }
    batch.send(pool, env, HandoffReason::Unreachable);
}
