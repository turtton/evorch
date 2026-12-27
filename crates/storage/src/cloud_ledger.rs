//! The durable records of cloud lanes (ADR 0056), beside the binding ledger: the
//! environment generations of a lane, every start recorded before it is sent, what became of
//! it, the waivers a human gave, and the restores that opened the ledger.
//!
//! Every row is written once and never changed, so the state of a start is derived from the
//! rows ([`start_state`]). Writes go through the [`StorageHandle`](crate::StorageHandle) of
//! the single writer. No product path writes these records yet.
//!
//! A row this build cannot decode is reported as such and does not stop the others. Only an
//! operation ID or a restore epoch that no build can have written refuses a whole restore
//! ([`LedgerCorrupt`]).

pub use crate::repo::cloud_environments::{
    CloudBinding, CloudBindingRead, DestroyRequest, ProviderTag,
};

/// Numbers the restores of one database; records made by a core carry the epoch of its
/// restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Epoch(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreMark {
    pub epoch: Epoch,
    pub at_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartKindTag {
    Create,
    Fork,
    Wake,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartOutcomeTag {
    Unknown,
    Effect,
    NoOp,
}

/// Derived by [`start_state`]; never stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartState {
    InFlight,
    Unknown,
    Resolved(StartOutcomeTag),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaiverSurface {
    Desktop,
    Web,
    Cli,
}

/// One generation of the environment of a lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incarnation {
    pub thread_id: String,
    pub incarnation: u32,
    pub provider: ProviderTag,
    pub env_name: String,
    pub epoch: Epoch,
    pub created_at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncarnationRead {
    Readable(Incarnation),
    Unreadable {
        /// `None` when the stored ID is not safe to name.
        thread_id: Option<String>,
    },
}

/// A start recorded before it was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartRecord {
    pub op_id: u64,
    pub thread_id: String,
    pub incarnation: u32,
    pub kind: StartKindTag,
    pub provider: ProviderTag,
    pub env_name: String,
    pub project_key: String,
    pub epoch: Epoch,
    pub recorded_at_ns: i64,
}

/// `op_id` always decodes here: one that no build can have written refuses the whole restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartRead {
    Readable(StartRecord),
    Unreadable {
        op_id: u64,
        /// `None` when the stored ID is not safe to name.
        thread_id: Option<String>,
        /// Present only when both the provider and the name are valid.
        env: Option<(ProviderTag, String)>,
        project_key: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutcomeRecord {
    pub op_id: u64,
    pub outcome: StartOutcomeTag,
    pub at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutcomeRead {
    Readable(OutcomeRecord),
    /// Proves nothing about its start.
    Unreadable {
        op_id: Option<u64>,
    },
}

/// What a waiver names, with every part of the identity it was given for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaiverTarget {
    /// A start whose record can be read.
    Start {
        thread_id: String,
        incarnation: u32,
        op_id: u64,
        kind: StartKindTag,
    },
    /// A start whose record cannot be read.
    Row { op_id: u64 },
}

impl WaiverTarget {
    pub fn op_id(&self) -> u64 {
        match self {
            Self::Start { op_id, .. } | Self::Row { op_id } => *op_id,
        }
    }
}

/// The human who gave a waiver. An agent or a federated peer cannot be expressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaiverProvenance {
    pub surface: WaiverSurface,
    /// Between 1 and 256 characters.
    pub client_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaiverRecord {
    pub waiver_id: u64,
    pub target: WaiverTarget,
    pub by: WaiverProvenance,
    pub at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaiverRead {
    Readable(WaiverRecord),
    /// Waives nothing and does not stop the same target from being waived again.
    Unreadable {
        waiver_id: Option<u64>,
        op_id: Option<u64>,
    },
}

/// Every row of the cloud ledger, each decoded on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudLedger {
    pub bindings: Vec<CloudBindingRead>,
    pub incarnations: Vec<IncarnationRead>,
    pub starts: Vec<StartRead>,
    pub outcomes: Vec<OutcomeRead>,
    pub waivers: Vec<WaiverRead>,
    /// Earlier restores whose time cannot be read.
    pub unreadable_restores: Vec<Epoch>,
}

/// One restore: the epoch it opened and the ledger as of that moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudRestore {
    pub mark: RestoreMark,
    pub ledger: CloudLedger,
}

/// An operation ID or a restore epoch that no build can have written: nothing was restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerCorrupt {
    pub table: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreTimeUnreadable {
    pub epoch: Epoch,
}

/// The state of one start. Only readable outcome rows count. A start of an earlier epoch, or
/// one whose record cannot be read (`readable_start_epoch` is `None`), is unknown.
pub fn start_state(
    op_id: u64,
    readable_start_epoch: Option<Epoch>,
    outcomes: &[OutcomeRead],
    current: Epoch,
) -> StartState {
    let mut unknown = false;
    for outcome in outcomes {
        match outcome {
            OutcomeRead::Readable(record) if record.op_id == op_id => match record.outcome {
                StartOutcomeTag::Unknown => unknown = true,
                resolved => return StartState::Resolved(resolved),
            },
            _ => {}
        }
    }
    if unknown || readable_start_epoch.is_none_or(|epoch| epoch < current) {
        StartState::Unknown
    } else {
        StartState::InFlight
    }
}

/// A start to record before it is sent. The environment and the project are copied from the
/// incarnation and binding records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCloudStart {
    pub thread_id: String,
    pub incarnation: u32,
    pub kind: StartKindTag,
    pub epoch: Epoch,
    pub at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartKey {
    pub thread_id: String,
    pub incarnation: u32,
    pub op_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartRefusal {
    NoRestore,
    StaleEpoch,
    NoBinding,
    BindingUnreadable,
    Fenced,
    NoIncarnation,
    IncarnationUnreadable,
    NotCurrentIncarnation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncarnationRefusal {
    NoRestore,
    StaleEpoch,
    NoBinding,
    BindingUnreadable,
    Fenced,
    InvalidName,
    NameTaken,
    /// The lane already has its first incarnation, under another name.
    Conflict(Incarnation),
    /// The lane already has an incarnation record that cannot be read.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutcomeRefusal {
    NotFound,
    /// The start record, or an outcome record that would block this one, cannot be read.
    Unreadable,
    Conflict(StartOutcomeTag),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaiverRefusal {
    NotFound,
    NotWaivable,
    AlreadyWaived(WaiverRecord),
}
