//! The durable records of cloud lanes (ADR 0056), beside the binding ledger: the
//! environment generations of a lane, every start and destroy recorded before it is sent,
//! what became of it, the end of a lane's ownership of an environment, the waivers a human
//! gave, the restores that opened the ledger, and the last use of each environment.
//!
//! Every row except a use record ([`EnvUse`]) is written once and never changed, so the
//! state of a start is derived from the rows ([`start_state`]), and so is the state of an
//! incarnation ([`CloudIncarnationState`]). Writes go through the
//! [`StorageHandle`](crate::StorageHandle) of the single writer. No product path writes these
//! records yet.
//!
//! A row this build cannot decode is reported as such and does not stop the others. Only an
//! operation ID of a start or a restore epoch that no build can have written refuses a whole
//! restore ([`LedgerCorrupt`]).

use std::collections::BTreeSet;

#[cfg(any(test, feature = "test-support"))]
pub use crate::repo::cloud_dispatch::hold_dispatch_commit;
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

/// What a destroy names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestroyTarget {
    /// The environment of one incarnation of a lane.
    Lane { thread_id: String, incarnation: u32 },
    /// An environment no lane ever had.
    Orphan {
        provider: ProviderTag,
        env_name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestroyOrigin {
    /// The host, after the close of the lane requested the destroy.
    LaneClose,
    /// The host, because the lane was not used for the idle period. It needs the binding of
    /// the lane, not its close. The host's own destroy of an environment is recorded once,
    /// whichever of `LaneClose` and `Idle` comes first.
    Idle,
    Human(WaiverProvenance),
}

/// A destroy to record before it is sent. The environment of a lane is copied from its
/// incarnation record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCloudDestroy {
    pub target: DestroyTarget,
    pub origin: DestroyOrigin,
    pub epoch: Epoch,
    pub at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestroyRecord {
    pub op_id: u64,
    pub provider: ProviderTag,
    pub env_name: String,
    pub target: DestroyTarget,
    pub origin: DestroyOrigin,
    pub epoch: Epoch,
    pub recorded_at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestroyRead {
    Readable(DestroyRecord),
    /// Each field is present only when that column alone decodes safely.
    Unreadable {
        op_id: Option<u64>,
        thread_id: Option<String>,
        provider: Option<ProviderTag>,
        env_name: Option<String>,
    },
}

/// What became of a destroy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyOutcomeTag {
    /// The provider verified the absence (its contract says so). Nothing else does.
    Confirmed,
    NotFound,
    NotConfirmed,
    Unknown,
    NotSent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestroyOutcomeRead {
    Readable {
        op_id: u64,
        outcome: DestroyOutcomeTag,
        at_ns: i64,
    },
    /// Proves nothing about its destroy.
    Unreadable { op_id: Option<u64> },
}

/// Why a lane no longer owns an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndCause {
    Absent,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEnvEnd {
    pub thread_id: String,
    pub incarnation: u32,
    pub cause: EndCause,
    pub epoch: Epoch,
    pub at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvEnd {
    pub provider: ProviderTag,
    pub env_name: String,
    pub thread_id: String,
    pub incarnation: u32,
    pub cause: EndCause,
    pub epoch: Epoch,
    pub at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvEndRead {
    Readable(EnvEnd),
    /// Each field is present only when that column alone decodes safely.
    Unreadable {
        thread_id: Option<String>,
        provider: Option<ProviderTag>,
        env_name: Option<String>,
    },
}

/// The environment names the ledger holds. Only an index for telling which environments are
/// orphans: nothing about the meaning of an unreadable row is inferred from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerNames {
    /// The stored provider and name texts, as they are.
    pub named: BTreeSet<(String, String)>,
    /// The table and thread of each row whose provider or name is not text.
    pub unnamed: Vec<(&'static str, Option<String>)>,
}

/// The destroy and end records, each row decoded on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudOwnership {
    pub destroys: Vec<DestroyRead>,
    pub destroy_outcomes: Vec<DestroyOutcomeRead>,
    pub ends: Vec<EnvEndRead>,
    pub names: LedgerNames,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestroyRefusal {
    NoRestore,
    StaleEpoch,
    NoBinding,
    BindingUnreadable,
    /// The close of the lane has not requested the destroy.
    NotRequested,
    NoIncarnation,
    IncarnationUnreadable,
    InvalidName,
    /// An orphan destroy of a name that a lane has.
    NameInLedger,
    /// An origin that only applies to the environment of a lane, used for an orphan.
    InvalidOrigin,
    AlreadyRecorded(DestroyRecord),
    /// The host's own destroy of this environment is recorded and cannot be read.
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyOutcomeRefusal {
    NotFound,
    /// The destroy record or its outcome record cannot be read.
    Unreadable,
    Conflict(DestroyOutcomeTag),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvEndRefusal {
    NoRestore,
    StaleEpoch,
    NoIncarnation,
    IncarnationUnreadable,
    /// An end record of this lane or environment cannot be read, or names only one of them.
    Unreadable,
}

/// What the time of a use record stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseBasis {
    /// A use of the environment.
    Use,
    /// No use is known: the time a restore first saw the environment.
    Restore,
}

/// Why a saved hold keeps an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldKind {
    /// A call that has not ended uses the environment.
    Unfinished,
    Unsettled,
    Unstated,
    GateUnreadable,
    GateMissing,
    Contradictory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedHold {
    pub kind: HoldKind,
    /// 1 to 256 characters, and present for [`HoldKind::Unfinished`].
    pub call_id: Option<String>,
    pub since_ns: i64,
}

/// A use and the current hold of an incarnation, to be saved. The environment is copied from
/// its incarnation record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEnvUse {
    pub thread_id: String,
    pub incarnation: u32,
    pub last_used_at_ns: i64,
    pub basis: UseBasis,
    /// Replaces the stored hold; `None` removes it.
    pub hold: Option<SavedHold>,
    pub epoch: Epoch,
}

/// The one use record of an incarnation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvUse {
    pub thread_id: String,
    pub incarnation: u32,
    pub provider: ProviderTag,
    pub env_name: String,
    /// The latest time ever saved for this incarnation.
    pub last_used_at_ns: i64,
    /// [`UseBasis::Use`] once a use was saved.
    pub basis: UseBasis,
    pub hold: Option<SavedHold>,
    pub epoch: Epoch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvUseRead {
    Readable(EnvUse),
    /// Each field is present only when that column alone decodes safely.
    Unreadable {
        thread_id: Option<String>,
        incarnation: Option<u32>,
        provider: Option<ProviderTag>,
        env_name: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvUseRefusal {
    NoRestore,
    StaleEpoch,
    NoIncarnation,
    IncarnationUnreadable,
    /// The stored use record of the incarnation cannot be read, or names another
    /// environment. It is left as it is.
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeAbsentRefusal {
    NoRestore,
    StaleEpoch,
    NotFound,
    /// The start is not a wake.
    NotWake,
    /// The start, its outcome or an end record cannot be read, or an end record names only
    /// the lane or only the environment.
    Unreadable,
    Conflict(StartOutcomeTag),
    NoIncarnation,
    IncarnationUnreadable,
}

/// What the ledger says about one incarnation of a lane, keyed by `(thread_id, incarnation)`.
///
/// No state proves that a call into the environment did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudIncarnationState {
    Live,
    /// The close of the lane requested the destroy and none is recorded.
    Closing,
    DestroyRecorded,
    /// Nothing is left to ask: the provider verified that the environment is gone.
    DestroyConfirmed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingPresence {
    Absent,
    Bound,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncarnationStateEntry {
    /// `None` when the column cannot be read.
    pub incarnation: Option<u32>,
    /// Present only when both the provider and the name are valid.
    pub env: Option<(ProviderTag, String)>,
    pub state: CloudIncarnationState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCloudIncarnations {
    pub binding: BindingPresence,
    /// The incarnation rows whose thread ID is, as text, exactly this thread's ID.
    pub incarnations: Vec<IncarnationStateEntry>,
    /// Whether an incarnation row has a thread ID that is not text: such a row may belong to
    /// any thread, this one included. A text ID belongs to the thread whose ID it equals,
    /// whether or not it is safe to show; whether an ID may be shown is a separate check
    /// (`lane_id_is_nameable`) that every display and log keeps using.
    pub unattributed_rows: bool,
}

/// One environment of a thread as a restore is told of it (ADR 0056 §10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryEnvironment {
    /// The provider's identifier of the environment: cloud lanes name every environment by
    /// its name (`cloud::EnvironmentId::new(env_name)`). The provider is the thread's binding's.
    pub env_name: String,
    /// The incarnation number, widened without loss (`u64::from(u32)`).
    pub incarnation: u64,
    pub state: CloudIncarnationState,
}

/// Why the environments of a thread cannot be told, which is not the same as none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvironmentsUnknown {
    /// An incarnation row whose thread ID is not text may be of this thread.
    UnattributedRows,
    /// An incarnation row of this thread whose number or environment cannot be read.
    UnidentifiedRow,
}

impl ThreadCloudIncarnations {
    /// The environments in the order of their incarnations. What the binding ledger holds does
    /// not change which environments there are.
    ///
    /// # Errors
    /// `UnattributedRows` first, then `UnidentifiedRow`: one such row makes the whole answer
    /// unknown. A readable row in an unknown state is known (its state is `Unknown`).
    pub fn recovery_environments(&self) -> Result<Vec<RecoveryEnvironment>, EnvironmentsUnknown> {
        if self.unattributed_rows {
            return Err(EnvironmentsUnknown::UnattributedRows);
        }
        self.incarnations
            .iter()
            .map(|entry| match (entry.incarnation, &entry.env) {
                (Some(incarnation), Some((_, env_name))) => Ok(RecoveryEnvironment {
                    env_name: env_name.clone(),
                    incarnation: u64::from(incarnation),
                    state: entry.state,
                }),
                _ => Err(EnvironmentsUnknown::UnidentifiedRow),
            })
            .collect()
    }
}

/// One remote tool call of the dispatch journal (ADR 0056 §10), to be recorded before its
/// call frame is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCloudDispatch {
    /// The id the call will have in the environment's ledger: a lowercase hyphenated UUID.
    pub record_id: String,
    pub run_id: String,
    pub interruption: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
    pub tool: String,
    pub env_id: String,
    pub incarnation: u64,
    pub at_ns: i64,
}

/// A recorded call. It does not show that the call was sent, and the absence of a record
/// does not show that a call was not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudDispatch {
    pub record_id: String,
    pub run_id: String,
    pub interruption: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
    pub tool: String,
    pub env_id: String,
    pub incarnation: u64,
    pub recorded_at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudDispatchRead {
    Readable(CloudDispatch),
    Unreadable {
        /// `None` when the stored ID is not safe to name.
        record_id: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchRefusal {
    /// The record ID, or the call of this run and interruption, is already recorded.
    Duplicate,
    /// The named field is out of bounds.
    Invalid(&'static str),
}
