//! The seam between the pool and the owner of environments.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use cloud::{CloudProvider, EnvironmentId};

use crate::connect::ConnectOptions;
use crate::install::ExecutorBundle;
use crate::protocol::{BlockedReason, StateSummary};

/// The generation of an environment. The owner gives each incarnation its own
/// [`EnvironmentId`], and the numbers only grow, also across restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Incarnation(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub env: EnvironmentId,
    pub incarnation: Incarnation,
}

/// Where the tools of a run execute.
#[async_trait]
pub trait RemoteExecutionResolver: Send + Sync {
    /// Called once in the run-local fork. No blocking I/O, and a local run is answered
    /// from memory.
    async fn resolve(&self, run: &ResolveRequest) -> Result<Resolution, ResolveError>;
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResolveRequest {
    pub run_id: String,
    pub thread_id: String,
}

impl ResolveRequest {
    pub fn new(run_id: impl Into<String>, thread_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            thread_id: thread_id.into(),
        }
    }
}

pub enum Resolution {
    Local,
    Cloud(CloudTarget),
}

#[derive(Clone)]
pub struct CloudTarget(pub Arc<dyn EnvironmentHandle>);

#[async_trait]
pub trait EnvironmentHandle: Send + Sync {
    /// Checks the environment again for every operation. Cancel-safe. The pool never wakes
    /// or creates an environment and puts no time limit on this.
    async fn lease(&self) -> Result<Box<dyn CallLease>, LeaseError>;
}

/// The right to use one environment. While the pool holds it the environment must not
/// sleep. Dropping it releases it; the drop must not block.
pub trait CallLease: Send + Sync + 'static {
    fn key(&self) -> &SessionKey;

    /// A handle to use. Holding it is not holding the lease.
    fn provider(&self) -> Arc<dyn CloudProvider>;
}

/// A call that is about to be written to an environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchEntry {
    /// The id the call will have in the environment's ledger.
    pub record_id: String,
    /// The environment and incarnation of the lease the call holds.
    pub key: SessionKey,
    pub run_id: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
    pub tool: String,
}

/// Where [`crate::session::SessionPool::dispatch_recorded`] notes a call before sending it,
/// so that the call can be asked about after a restart.
#[async_trait]
pub trait DispatchJournal: Send + Sync {
    /// `Ok` only once the entry is durable: the call is written after that. Must not block
    /// the thread. The future is dropped when the call is cancelled or its slot retired,
    /// so an entry alone does not show that its call was sent.
    async fn record(&self, entry: &DispatchEntry) -> Result<(), JournalError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JournalErrorKind {
    Duplicate,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the call was not journaled ({kind:?}): {detail}")]
pub struct JournalError {
    pub kind: JournalErrorKind,
    pub detail: String,
}

/// Hears what the pool cannot settle itself. Called outside the pool's locks; it must not
/// block, and may call [`crate::session::SessionPool::close`].
pub trait PoolObserver: Send + Sync + 'static {
    /// The calls and their leases are the observer's from here on. Recreating the
    /// environment is for the lead or the user, never automatic.
    fn handoff(&self, handoff: Handoff);

    /// A call was refused because another one holds the environment.
    fn blocked(&self, key: &SessionKey, notice: &BlockedNotice);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HandoffReason {
    /// A newer incarnation of the same environment id took the slot.
    Replaced,
    /// The ledger will not reach a proof of the stop.
    Unsettleable,
    /// The call could not be asked about.
    Unreachable,
    /// The call's horizon passed. This proves nothing about the call.
    Expired,
}

/// Calls without a proof of their stop. `leases[i]` belongs to `calls[i]`.
pub struct Handoff {
    pub key: SessionKey,
    pub reason: HandoffReason,
    pub calls: Vec<UnconfirmedCall>,
    pub leases: Vec<Box<dyn CallLease>>,
}

impl fmt::Debug for Handoff {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Handoff")
            .field("key", &self.key)
            .field("reason", &self.reason)
            .field("calls", &self.calls)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnconfirmedCause {
    /// The call frame was written and no result had been settled.
    InFlight,
    /// A result arrived without the proof of the stop.
    NotProven,
    /// The connection was lost before the call was settled.
    Lost,
    /// Taken over with [`crate::session::SessionPool::adopt`].
    Adopted,
}

/// A call that may have run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnconfirmedCall {
    pub record_id: String,
    pub run_id: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
    pub tool: String,
    pub cause: UnconfirmedCause,
    /// What the ledger said last. Untrusted.
    pub last_observed: Option<StateSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloseReport {
    pub closed: Vec<SessionKey>,
    pub possibly_executed: Vec<UnconfirmedCall>,
}

/// Why a slot is retired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CloseReason {
    /// The owner retires the incarnation or destroys the environment.
    Closed,
    /// A newer incarnation took over.
    Replaced,
    /// The core is stopping.
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct PoolConfig {
    pub bundle: Arc<ExecutorBundle>,
    pub connect: ConnectOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LeaseErrorKind {
    NotReady,
    Closed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("no lease on the environment ({kind:?}): {detail}")]
pub struct LeaseError {
    pub kind: LeaseErrorKind,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("where the run executes could not be resolved: {detail}")]
pub struct ResolveError {
    pub detail: String,
}

/// The gate of an environment is held, or cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedNotice {
    pub holder: Option<String>,
    pub holder_state: Option<StateSummary>,
    pub reason: BlockedReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AdoptRejectReason {
    /// The control's session slot is gone.
    Retired,
    /// A lease is not on the control's environment and incarnation.
    KeyMismatch,
}

/// Nothing was adopted; the leases given were dropped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the calls were not adopted: {reason:?}")]
pub struct AdoptRejected {
    pub calls: Vec<UnconfirmedCall>,
    pub reason: AdoptRejectReason,
}
