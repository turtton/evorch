//! The core side of cloud lane tool calls (ADR 0056): one [`SessionPool`] per core
//! dispatches calls to the executors of live environments.
//!
//! * The owner of environments implements [`EnvironmentHandle`], [`CallLease`] and
//!   [`PoolObserver`].
//! * A call is written once. After the connection is lost the pool only asks about it.
//! * A result and the proof that the call stopped are different facts. The pool keeps a
//!   call's [`CallLease`] until the proof, or hands both to the owner
//!   ([`PoolObserver::handoff`]).
//! * Only [`RemoteOutcome::NotStarted`] and [`RemoteOutcome::NotSent`] say that a call did
//!   not run.
//!
//! The pool keeps everything in memory. [`SessionPool::dispatch_recorded`] notes a call in
//! the owner's [`DispatchJournal`] before sending it, and [`recovery`] asks about such calls
//! after a restart of the core. Nothing in the product uses either of them yet.
//!
//! Locks are taken pool first, then a session's routes. Neither is held across an await,
//! and no lease is dropped and no observer called under them.

mod call;
mod conn;
mod outcome;
mod pool;
pub mod recovery;
mod seam;
mod settle;

use std::sync::{Mutex, MutexGuard, PoisonError};

pub use call::{PendingCall, RemoteCall};
pub use outcome::{DeathCause, NotSent, Refusal, RemoteOutcome, UnknownReason};
pub use pool::{Control, ControlError, SessionPool};
pub use seam::{
    AdoptRejectReason, AdoptRejected, BlockedNotice, CallLease, CloseReason, CloseReport,
    CloudTarget, DispatchEntry, DispatchJournal, EnvironmentHandle, Handoff, HandoffReason,
    Incarnation, JournalError, JournalErrorKind, LeaseError, LeaseErrorKind, PoolConfig,
    PoolObserver, RemoteExecutionResolver, Resolution, ResolveError, ResolveRequest, SessionKey,
    UnconfirmedCall, UnconfirmedCause,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Points of the pool a test can observe. Outside `test-support` nothing listens.
#[cfg_attr(not(feature = "test-support"), allow(dead_code, unreachable_pub))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeEvent {
    /// A lease is in its slot.
    Admitted,
    /// A call waits because another call holds the environment's permit.
    PermitWaiting,
    /// A connection attempt started.
    Connecting,
    /// An operation waits for an attempt another one started.
    JoinedConnecting,
    /// The last lease went away and the attempt was abandoned.
    ConnectInvalidated,
    /// The call frame is with the writer.
    Sent,
    /// The call's result frame arrived.
    ResultReceived,
    /// Before the result is settled in the slot. A test can hold it here.
    BeforeFinish,
    /// A session is dead and detached; its waiters do not know yet. A test can hold it here.
    DieBeforeNotify,
}

#[cfg(feature = "test-support")]
pub(crate) use crate::testing::PoolProbe as Hooks;

#[cfg(not(feature = "test-support"))]
#[derive(Default)]
pub(crate) struct Hooks {}

#[cfg(not(feature = "test-support"))]
impl Hooks {
    pub(crate) fn emit(&self, _event: ProbeEvent) {}

    pub(crate) async fn pause(&self, _event: ProbeEvent) {}

    pub(crate) fn defer(
        &self,
        _runtime: &tokio::runtime::Handle,
        _event: ProbeEvent,
        run: impl FnOnce() + Send + 'static,
    ) {
        run();
    }
}

#[cfg(test)]
mod tests;
