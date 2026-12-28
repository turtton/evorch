//! What a dispatched call reports, and what each answer of an executor means for the
//! call's lease.

use crate::protocol::{
    CancelCause, MAX_CONTENT, MAX_IMAGES, MAX_WHOLE_TEXT, Outcome, RejectReason, State, StateKind,
    StateSummary, WireResult, is_call_id,
};

use super::seam::{BlockedNotice, HandoffReason, JournalError, LeaseError, UnconfirmedCause};

/// The result of one dispatched call. A `WireResult` here has passed only the bounds of
/// the protocol; its content is untrusted.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum RemoteOutcome {
    /// The tool returned. With `settled == false` the result is usable but the call is not
    /// settled.
    Completed {
        result: WireResult,
        settled: bool,
        /// Read from the ledger after the connection was lost.
        recovered: bool,
    },
    Cancelled {
        /// Unknown when read from the ledger.
        cause: Option<CancelCause>,
        settled: bool,
        recovered: bool,
    },
    /// The executor refused the call frame on the connection it was written to: the call
    /// did not run.
    NotStarted(Refusal),
    /// Not one byte of the call was written: the call did not run.
    NotSent(NotSent),
    /// The call may have run.
    Unknown {
        reason: UnknownReason,
        /// Untrusted.
        observed: Option<StateSummary>,
        /// Whether `observed` is final.
        settled: bool,
    },
}

/// The live refusals of the executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Rejected(RejectReason),
    Busy,
    Blocked(BlockedNotice),
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotSent {
    /// An id of the request is over its bound.
    InvalidRequest,
    /// The call frame is over the frame limit.
    TooLarge,
    Cancelled,
    Lease(LeaseError),
    /// A newer incarnation has the slot.
    StaleIncarnation,
    /// The incarnation was closed.
    Closed,
    /// A newer incarnation replaced it while the call waited.
    Retired,
    Shutdown,
    /// The executor bundle could not be placed.
    Install(String),
    /// The executor did not answer the connection.
    Connect(String),
    /// The session died before the call could be written.
    ConnectionLost,
    /// The dispatch journal did not record the call.
    Journal(JournalError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnknownReason {
    Transport(DeathCause),
    Closed,
    Retired,
    /// The call's horizon passed.
    Expired,
    /// The executor had a record of this id already.
    Duplicate,
    /// The answer was over a bound of the protocol.
    InvalidResult,
}

/// Why a connection to an executor was given up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeathCause {
    /// The stream ended.
    Eof,
    /// A line was not a frame, or the stream failed.
    Frame,
    /// A frame that does not answer anything asked, or is over a bound.
    Violation,
    /// The executor reported that it cannot go on.
    Fatal,
    WriteFailed,
    /// A query, cancel or list was not answered in time.
    RequestTimeout,
    /// A call's horizon passed while its result was still awaited here.
    CallExpired,
    /// Another executor took over the environment's ledger.
    Superseded,
    /// The pool closed the session.
    Closed,
}

/// What happens to a call's lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Disposition {
    /// The call is settled, or did not run.
    Release,
    /// Ask again later.
    Keep(UnconfirmedCause, Option<StateSummary>),
    /// No more asking will settle it here.
    Handoff(HandoffReason, UnconfirmedCause, Option<StateSummary>),
}

/// What a state of the ledger lets the pool expect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fate {
    Final,
    /// A live executor holds the call and will end it.
    Running,
    Unsettleable,
}

pub(super) fn fate(state: StateKind) -> Fate {
    match state {
        StateKind::Finished
        | StateKind::FinishedUnreadable
        | StateKind::Interrupted
        | StateKind::NotExecuted => Fate::Final,
        StateKind::Running | StateKind::Stopping => Fate::Running,
        StateKind::ResultUnsettled
        | StateKind::StopUnconfirmed
        | StateKind::Unknown
        | StateKind::NoRecord => Fate::Unsettleable,
    }
}

/// The bounds a result must keep. `parent` says whether the call has a parent call, which
/// alone may carry the whole text.
pub(super) fn within_bounds(result: &WireResult, parent: bool) -> bool {
    result.content.len() <= MAX_CONTENT
        && result.images.len() <= MAX_IMAGES
        && result
            .whole_text
            .as_ref()
            .is_none_or(|text| parent && text.len() <= MAX_WHOLE_TEXT)
}

pub(super) fn state_within_bounds(state: &State, parent: bool) -> bool {
    match state {
        State::Finished { result } => within_bounds(result, parent),
        State::Stopping { result } | State::ResultUnsettled { result } => result
            .as_ref()
            .is_none_or(|result| within_bounds(result, parent)),
        _ => true,
    }
}

/// The answer to the call frame, on the connection it was written to.
pub(super) fn from_result(outcome: Outcome) -> (RemoteOutcome, Disposition) {
    let not_proven = Disposition::Keep(UnconfirmedCause::NotProven, None);
    let proven = |stopped| {
        if stopped {
            Disposition::Release
        } else {
            not_proven
        }
    };
    let refused = |refusal| (RemoteOutcome::NotStarted(refusal), Disposition::Release);
    match outcome {
        Outcome::Completed { result, stopped } => (
            RemoteOutcome::Completed {
                result,
                settled: stopped,
                recovered: false,
            },
            proven(stopped),
        ),
        Outcome::Cancelled { stopped, cause } => (
            RemoteOutcome::Cancelled {
                cause: Some(cause),
                settled: stopped,
                recovered: false,
            },
            proven(stopped),
        ),
        Outcome::Rejected { reason } => refused(Refusal::Rejected(reason)),
        Outcome::Busy => refused(Refusal::Busy),
        Outcome::Blocked {
            holder,
            holder_state,
            reason,
        } => refused(Refusal::Blocked(BlockedNotice {
            holder: holder.filter(|holder| is_call_id(holder)),
            holder_state,
            reason,
        })),
        Outcome::Superseded => refused(Refusal::Superseded),
        // A record of this id exists, so this is not a refusal of an unstarted call.
        Outcome::Duplicate { state } => {
            let settled = fate(state.state) == Fate::Final;
            let lost = UnconfirmedCause::Lost;
            let disposition = match fate(state.state) {
                Fate::Final => Disposition::Release,
                Fate::Running => Disposition::Keep(lost, Some(state)),
                Fate::Unsettleable => {
                    Disposition::Handoff(HandoffReason::Unsettleable, lost, Some(state))
                }
            };
            (
                RemoteOutcome::Unknown {
                    reason: UnknownReason::Duplicate,
                    observed: Some(state),
                    settled,
                },
                disposition,
            )
        }
    }
}

/// The answer to the one query sent after the connection of a call was lost.
pub(super) fn from_state(state: State, reason: UnknownReason) -> (RemoteOutcome, Disposition) {
    let observed = state.summary();
    let fate = fate(observed.state);
    let disposition = match fate {
        Fate::Final => Disposition::Release,
        Fate::Running => Disposition::Keep(UnconfirmedCause::Lost, Some(observed)),
        Fate::Unsettleable => Disposition::Handoff(
            HandoffReason::Unsettleable,
            UnconfirmedCause::Lost,
            Some(observed),
        ),
    };
    let settled = fate == Fate::Final;
    let unknown = RemoteOutcome::Unknown {
        reason,
        observed: Some(observed),
        settled,
    };
    let outcome = match state {
        State::Finished { result }
        | State::Stopping {
            result: Some(result),
        }
        | State::ResultUnsettled {
            result: Some(result),
        } => RemoteOutcome::Completed {
            result,
            settled,
            recovered: true,
        },
        State::Interrupted => RemoteOutcome::Cancelled {
            cause: None,
            settled,
            recovered: true,
        },
        // `not_executed` seen after a loss is no refusal of the frame that was written.
        _ => unknown,
    };
    (outcome, disposition)
}
