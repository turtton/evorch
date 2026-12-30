//! Control of cloud environments (ADR 0056): what the single owner of one provider's
//! environments decides from the ledger and from the provider's answers.
//!
//! [`classify`] reads the answer of a control operation, [`ownership`] derives from the
//! ledger which environments the lanes own, and [`observe`] reads one list of the provider.
//! These are pure; sending, recording and applying to [`crate::cap`] belong to [`actor`].

use cloud::EnvState;
use storage::cloud_ledger::{ProviderTag, StartOutcomeTag};

use crate::cap::{EnvKey, Evidence, ObligationId, ThreadKey};

pub mod actor;
pub mod classify;
pub mod observe;
pub mod ownership;

#[cfg(all(test, unix))]
mod tests;

/// What a create, wake or sleep did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpResult {
    /// It took effect and left the environment in `state`.
    Effect {
        state: EnvState,
    },
    NoOp(NoOpCause),
    /// It may have taken effect.
    Unknown,
}

/// Why an operation is known to have had no effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoOpCause {
    /// Nothing was sent.
    Unsent,
    /// The provider refused the request.
    NoEffect,
    /// The environment does not exist; the request may have been sent.
    Absent,
}

impl OpResult {
    /// What is recorded about a start with this result.
    #[must_use]
    pub const fn outcome(self) -> StartOutcomeTag {
        match self {
            Self::Effect { .. } => StartOutcomeTag::Effect,
            Self::NoOp(_) => StartOutcomeTag::NoOp,
            Self::Unknown => StartOutcomeTag::Unknown,
        }
    }

    /// What the cap learns about a start with this result.
    #[must_use]
    pub const fn evidence(self) -> Evidence {
        match self {
            Self::Effect { .. } => Evidence::DefinitiveEffect,
            Self::NoOp(_) => Evidence::ProvenNoOp,
            Self::Unknown => Evidence::Unknown,
        }
    }
}

/// What an environment a list shows is, by the ledger and its name. The first that applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvClass {
    /// The environment of this incarnation of a lane.
    Lane { thread: ThreadKey, incarnation: u32 },
    /// A person asked to destroy it while no lane had it.
    Disposed,
    /// No row names it and it has the name of this install.
    Orphan {
        /// An incarnation row cannot be read, so a lane may still have it.
        ambiguous: bool,
    },
    /// A row names it and no readable incarnation or destroy of an orphan does.
    RowOnly,
    /// Not named by this install.
    Foreign,
}

/// Which lanes an unreadable destroy record may be about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoDestroyScope {
    Thread(ThreadKey),
    /// Every lane of this install: the record names no thread either.
    Install,
}

/// Why no destroy of the environment of a closed lane is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unrecorded {
    /// The lane was closed before the restore: a destroy may have been sent and its record
    /// lost, so none is sent automatically.
    ClosedBeforeRestore,
    /// A destroy record that cannot be read halts the automatic destroys.
    AutoDestroyHalted,
    /// No create or fork of the lane is known to have taken effect.
    CreateUnproven,
    /// The storage failed the record; the next reconcile tries again.
    RecordFailed,
}

/// Something in the ledger that limits what may be done, to be shown while it is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// A destroy, destroy outcome or end row that cannot be read, with the columns that can.
    UnreadableOwnershipRow {
        table: &'static str,
        thread_id: Option<String>,
        provider: Option<ProviderTag>,
        env_name: Option<String>,
        op_id: Option<u64>,
    },
    /// A destroy whose environment name cannot be read may already have been sent for any
    /// environment in this scope, so none there may be destroyed automatically.
    AutoDestroyHalted(AutoDestroyScope),
    /// The last list of the provider failed; the next reconcile asks again.
    ListFailed,
    /// The storage failed a write about this environment; every reconcile retries it.
    PendingWrite {
        thread: ThreadKey,
        incarnation: u32,
        env: EnvKey,
    },
    /// The ledger refused a write about this environment for good: it is quarantined.
    WriteRefused {
        thread: ThreadKey,
        incarnation: u32,
        env: EnvKey,
    },
    /// A waiver was committed and the cap refused it.
    WaiverNotApplied { id: ObligationId },
    /// The environment of a closed lane may be there and no destroy of it is recorded.
    DestroyUnrecorded {
        thread: ThreadKey,
        incarnation: u32,
        env: EnvKey,
        cause: Unrecorded,
    },
    /// The storage failed to record what a destroy did; every reconcile retries it.
    DestroyOutcomePending { op_id: u64, env: EnvKey },
    /// The ledger refused the record of what a destroy did for good.
    DestroyOutcomeRefused { op_id: u64, env: EnvKey },
    /// The sessions of an environment the lane still has were closed for a dispose that could
    /// not be recorded: this process starts nothing on it.
    SessionsClosed {
        thread: ThreadKey,
        incarnation: u32,
        env: EnvKey,
    },
}
