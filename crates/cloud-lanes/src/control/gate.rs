//! What the gate of an environment says about the calls made on it, and what follows from
//! that for putting the environment to sleep.

use cloud::EnvironmentId;

use super::clock::BoxFuture;

/// The ID of the call that holds a gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallId(pub String);

/// What one read of a gate said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateRead {
    Free,
    Held {
        holder: CallId,
        state: HeldState,
    },
    /// The gate record cannot be read.
    Unreadable,
    Missing,
    /// The answer contradicts itself or names a holder that is no record ID.
    InvalidHolder,
    /// No answer. A failure is never a free gate.
    Failed(GateFailure),
}

/// What is said about the call that holds a gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldState {
    Final,
    Running,
    Unsettled,
    /// The holder has no state.
    Unstated,
}

/// Why a gate could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateFailure {
    NoSession,
    Transport,
    Retired,
    TimedOut,
    Other,
}

/// Reads the gate of one environment.
///
/// A read must not wake the environment and must not take a use lease: the read itself would
/// count as a use and no environment would ever be found unused.
pub trait GateProbe: Send + Sync {
    /// Called on the actor: it must not block. The future runs in a task of the actor, which
    /// drops it when the read takes too long or the actor stops.
    fn read(&self, env: &EnvironmentId, incarnation: u32) -> BoxFuture<'static, GateRead>;
}

/// What is wrong with the record of the calls of an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnomalyKind {
    Unsettled,
    Unstated,
    GateUnreadable,
    GateMissing,
    Contradictory,
}

/// Why an environment is not put to sleep by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HoldCause {
    /// A call that has not ended uses the environment.
    Unfinished(CallId),
    /// Waiting alone will not mend these.
    Anomaly {
        kind: AnomalyKind,
        holder: Option<CallId>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Nothing goes on with the environment.
    Clear,
    Hold(HoldCause),
    /// Nothing was learnt: ask again.
    Retry,
}

/// The longest call ID a use record keeps.
const CALL_ID_MAX_CHARS: usize = 256;

/// Whether a holder can be a record ID. A hold is saved with its holder, and the ledger keeps
/// only 1 to 256 characters and counts them up to the first NUL.
fn is_record_id(holder: &CallId) -> bool {
    let id = &holder.0;
    !id.is_empty() && !id.contains('\0') && id.chars().count() <= CALL_ID_MAX_CHARS
}

pub(super) fn verdict(read: &GateRead) -> Verdict {
    let anomaly = |kind, holder: Option<&CallId>| {
        Verdict::Hold(HoldCause::Anomaly {
            kind,
            holder: holder.cloned(),
        })
    };
    match read {
        GateRead::Free
        | GateRead::Held {
            state: HeldState::Final,
            ..
        } => Verdict::Clear,
        GateRead::Held { holder, .. } if !is_record_id(holder) => {
            anomaly(AnomalyKind::Contradictory, None)
        }
        GateRead::Held {
            holder,
            state: HeldState::Running,
        } => Verdict::Hold(HoldCause::Unfinished(holder.clone())),
        GateRead::Held {
            holder,
            state: HeldState::Unsettled,
        } => anomaly(AnomalyKind::Unsettled, Some(holder)),
        GateRead::Held {
            holder,
            state: HeldState::Unstated,
        } => anomaly(AnomalyKind::Unstated, Some(holder)),
        GateRead::Unreadable => anomaly(AnomalyKind::GateUnreadable, None),
        GateRead::Missing => anomaly(AnomalyKind::GateMissing, None),
        GateRead::InvalidHolder => anomaly(AnomalyKind::Contradictory, None),
        GateRead::Failed(_) => Verdict::Retry,
    }
}
