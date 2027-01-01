//! The non-wire description of one continuation boundary of a Claude Agent SDK request
//! (ADR 0048, the b2 plan's "boundary type").
//!
//! The runtime knows *why* a run's next SDK request is special: the run was restored by a
//! planned handoff or by a cold start, it was sealed on a tool wait, its history was just
//! compacted, or it moved to another role-chain member. It declares those facts once, as one
//! [`SdkBoundary`], and attaches the declaration to the single request they describe. The
//! type carries facts only. It authorises no continuation path, never reaches a wire request
//! (the request field is `serde(skip)` and no wire builder reads it) and no provider but the
//! SDK backend looks at it.
//!
//! A declaration is valid for one attempt of one run toward one member:
//!
//! * [`SdkBoundary::offer`] is the runtime's side. The first attempt a request is built for
//!   leaves the `Declared` phase for good, whatever its member or backend; only an attempt
//!   toward the declared member (when it names one) on the SDK backend gets a handle.
//! * [`SdkBoundary::claim`] is the SDK client's side. It accepts only an offered handle,
//!   for the declared run and the member the request is routed to, and only once.
//!
//! So a request for another member, a retry or fallback after a failed attempt, and every
//! later ordinary request find the boundary spent and carry nothing.
//!
//! Diagnoses of a missing transcript copy or a version difference are recorded against the
//! boundary ([`ClaimedBoundary::diagnose`]), so they name the restart they belong to.

use std::{
    fmt,
    sync::{Arc, Mutex, PoisonError},
};

/// What a restart changed, as far as the runtime could establish it. A field the runtime
/// does not know is `None`; nothing here is inferred.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestartFact {
    /// The build that stopped the run.
    pub old_build: Option<String>,
    /// The build that restored it.
    pub new_build: Option<String>,
    /// Fingerprint of the tool catalog the run last sent.
    pub old_catalog: Option<String>,
    /// Fingerprint of the tool catalog the restored run sends.
    pub new_catalog: Option<String>,
    /// Digest of the ordered effective tool catalog the run's last step was sent with, and of
    /// the one the restored run is to send (`effective_catalog_digest` of the evidence's old and
    /// new tool lists). The SDK client holds them against its own binding and request.
    pub old_effective: Option<String>,
    pub new_effective: Option<String>,
}

fn named(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|text| !text.trim().is_empty())
}

impl RestartFact {
    /// The old and new effective catalog digests, when this fact is the runtime's consumed tool
    /// evidence for a change of build: both builds named and different, and every fingerprint
    /// and digest present and not empty. A fact the runtime filled in from nothing, one with an
    /// empty value, or one of a run that stayed on its build names no pair.
    #[must_use]
    pub fn effective_catalogs(&self) -> Option<(&str, &str)> {
        let (old_build, new_build) = (named(&self.old_build)?, named(&self.new_build)?);
        named(&self.old_catalog)?;
        named(&self.new_catalog)?;
        (old_build != new_build).then_some(())?;
        Some((named(&self.old_effective)?, named(&self.new_effective)?))
    }
}

/// A run restored with no restart activation whose saved SDK session was last sent a tool
/// catalog the runtime holds evidence of, and which the runtime proved differs from the one this
/// build sends only by a change an ordinary restart may carry (`restart`, as for a planned or
/// cold restart). It authorises nothing by itself: the SDK client accepts it only when the
/// `evidence` token names the very record it reads (see `Binding` evidence in the SDK client).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoredFact {
    /// What changed, with the old and new effective catalog digests.
    pub restart: RestartFact,
    /// The token of the saved record the runtime derived the change from (opaque: the SDK
    /// client's digest of the whole record it read).
    pub evidence: String,
}

/// One fact behind a boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundaryFact {
    /// A planned core handoff consumed its tool evidence for this run.
    Planned(RestartFact),
    /// A run restored without an activation: its saved session's catalog evidence proves the
    /// change of catalog. Declared alone; no other fact stands beside it.
    Restored(RestoredFact),
    /// The run was restored by a cold start: no handoff proof stands behind it.
    Cold(RestartFact),
    /// A restored run whose saved SDK session was started with another tool catalog than the one
    /// the request sends, with no restart activation and no catalog evidence that proves the
    /// change. It is never declared: the runtime builds it to ask whether a host summary
    /// replaces the session (`restart_summary_finding`) and to stage that summary, next to the
    /// compaction's own fact and nothing else. It proves nothing (`restart` carries no
    /// fingerprints or digests; `old_build` is the build the record's own catalog evidence
    /// names, for the record the `evidence` token names), and it authorises nothing by itself.
    Unactivated {
        restart: RestartFact,
        /// The token of the saved record `restart.old_build` was read from, if any.
        evidence: Option<String>,
    },
    /// The run stopped sealed on a tool wait; these are the calls of that wait.
    Seal { calls: Vec<String> },
    /// The run stopped at a safe point (`stopped_at`) after a tool batch finished on the host:
    /// these are the calls of that batch, in order, and the host holds every result. The SDK
    /// session never received them (b2 plan, U3), except with [`StopPoint::Unknown`], where the
    /// host cannot prove it.
    CompletedBatch {
        calls: Vec<String>,
        stopped_at: StopPoint,
    },
    /// A host compaction committed this checkpoint.
    Compaction { checkpoint: String },
    /// The run moved to this role-chain member (an opaque routing identity).
    Member { to: String },
    /// A run that had finished and whose SDK session ended with it is continued in place by a
    /// message of its user. Declared beside the compaction that carries the host summary, and
    /// nothing else: it is not a restart and says nothing about one.
    Finished(FinishedFact),
}

/// How a finished run ended, and whether the host can prove its last request was settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinishedFact {
    pub phase: FinishedPhase,
    /// The host cannot prove that the run's last SDK request was settled: the summary and the
    /// boundary record mark the new session's input as a possible duplicate.
    pub last_request_unknown: bool,
    /// The one explicit redo of a continuation that was started and never taken over: the
    /// started boundary's record the host proved its history against.
    pub redo: Option<RedoEvidence>,
}

/// The digest of the bytes of a started continuation's record. The stage of a redo goes on
/// only over the very record the host verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedoEvidence(pub [u8; 32]);

/// The terminal phase a continued run was in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishedPhase {
    Done,
    Error,
    Stopped,
}

impl FinishedPhase {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Error => "error",
            Self::Stopped => "stopped",
        }
    }
}

/// The safe point a run stopped at with a completed tool batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopPoint {
    /// Right after the batch's results were applied: the SDK never received them.
    ToolsApplied,
    /// Right before the next model request: the SDK never received them.
    BeforeModelRequest,
    /// Nothing proves where the run stopped: the SDK session may already have received the
    /// results. It stands beside an unactivated restore only, never a planned or cold restart.
    Unknown,
}

impl StopPoint {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolsApplied => "tools_applied",
            Self::BeforeModelRequest => "before_model_request",
            Self::Unknown => "unknown",
        }
    }
}

/// The kind of a [`BoundaryFact`], for reports and for "at most one of each".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BoundaryFactKind {
    Planned,
    Restored,
    Cold,
    Unactivated,
    Seal,
    CompletedBatch,
    Compaction,
    Member,
    Finished,
}

impl BoundaryFactKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Restored => "restored",
            Self::Cold => "cold",
            Self::Unactivated => "unactivated",
            Self::Seal => "seal",
            Self::CompletedBatch => "completed_batch",
            Self::Compaction => "compaction",
            Self::Member => "member",
            Self::Finished => "finished",
        }
    }
}

impl BoundaryFact {
    #[must_use]
    pub const fn kind(&self) -> BoundaryFactKind {
        match self {
            Self::Planned(_) => BoundaryFactKind::Planned,
            Self::Restored(_) => BoundaryFactKind::Restored,
            Self::Cold(_) => BoundaryFactKind::Cold,
            Self::Unactivated { .. } => BoundaryFactKind::Unactivated,
            Self::Seal { .. } => BoundaryFactKind::Seal,
            Self::CompletedBatch { .. } => BoundaryFactKind::CompletedBatch,
            Self::Compaction { .. } => BoundaryFactKind::Compaction,
            Self::Member { .. } => BoundaryFactKind::Member,
            Self::Finished(_) => BoundaryFactKind::Finished,
        }
    }
}

/// Which part of the saved version record differs from the build now serving the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VersionField {
    Sdk,
    ClaudeCode,
    Node,
}

impl VersionField {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sdk => "sdk",
            Self::ClaudeCode => "claude_code",
            Self::Node => "node",
        }
    }
}

/// How the confirmed transcript copy cannot be trusted (and the record holds nothing unfinished),
/// for a restart's host summary. A copy that is longer than the confirmed position is not one of
/// these: it stays refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyFault {
    /// The copy exists but cannot be read (an I/O error or a damaged file).
    Unreadable,
    /// The copy ends before the confirmed position: a lost tail.
    TailMissing,
    /// The copy has the confirmed shape with other content.
    ContentAltered,
    /// The copy's opaque provider blocks (thinking) are not the confirmed ones.
    OpaqueMismatch,
}

impl CopyFault {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unreadable => "unreadable",
            Self::TailMissing => "tail_missing",
            Self::ContentAltered => "content_altered",
            Self::OpaqueMismatch => "opaque_mismatch",
        }
    }
}

/// What a refused resume found, in the terms of the boundary's restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// The record or the transcript copy it vouches for does not exist (a read that merely
    /// failed is not this).
    CopyMissing,
    /// The saved record was written by another version.
    VersionDifference(Vec<VersionField>),
    /// The completed tool batch of the last step was never returned to the SDK session: the
    /// host holds every result (b2 plan, U3).
    CompletedBatch,
    /// The saved session was started with another tool catalog than the request's, and nothing
    /// proves why; nothing else differs.
    CatalogChanged,
    /// The transcript copy cannot be trusted: it is unreadable, ends before the confirmed
    /// position, or differs from it in content or opaque blocks. The record holds no turn,
    /// first request or call that is unfinished.
    CopyDiverged(CopyFault),
}

/// A finding tied to the boundary (and so the restart) it was made for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundaryDiagnosis {
    pub boundary_id: String,
    pub run_id: String,
    pub facts: Vec<BoundaryFactKind>,
    pub finding: Finding,
}

impl fmt::Display for BoundaryDiagnosis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let facts = self
            .facts
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>()
            .join("+");
        write!(
            f,
            "boundary {} of {} ({facts}): ",
            self.boundary_id, self.run_id
        )?;
        match &self.finding {
            Finding::CopyMissing => f.write_str("the session copy is missing"),
            Finding::CompletedBatch => f.write_str(
                "the session record still waits for a completed tool batch whose results the host holds",
            ),
            Finding::CatalogChanged => {
                f.write_str("the saved session was started with another tool catalog")
            }
            Finding::CopyDiverged(fault) => {
                write!(f, "the session copy cannot be trusted ({})", fault.as_str())
            }
            Finding::VersionDifference(fields) => write!(
                f,
                "the saved session was written by another version ({})",
                fields
                    .iter()
                    .map(|field| field.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// Why a declaration cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundaryError {
    EmptyId,
    EmptyRun,
    NoFacts,
    /// Two facts of one kind, a planned and a cold restart together, or a restored fact beside
    /// any other.
    Conflict(BoundaryFactKind, BoundaryFactKind),
    /// A member fact with no identity names no member.
    EmptyMember,
    /// A completed batch with no call, or with a call that has no identity, names no batch.
    EmptyBatch,
}

impl fmt::Display for BoundaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyId => f.write_str("a boundary needs an identity"),
            Self::EmptyRun => f.write_str("a boundary needs the run it belongs to"),
            Self::NoFacts => f.write_str("a boundary needs at least one fact"),
            Self::Conflict(a, b) => {
                write!(
                    f,
                    "boundary facts {} and {} cannot stand together",
                    a.as_str(),
                    b.as_str()
                )
            }
            Self::EmptyMember => f.write_str("a member fact needs a member identity"),
            Self::EmptyBatch => f.write_str("a completed batch needs the calls it was made of"),
        }
    }
}

impl std::error::Error for BoundaryError {}

/// Why a boundary is not valid for the request that carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryRefusal {
    /// The boundary was declared for another run.
    OtherRun,
    /// The request is routed to another member, or to none that can be proven.
    OtherMember,
    /// The boundary never went through [`SdkBoundary::offer`].
    NotOffered,
    /// An attempt already used it (or it was offered to an attempt it does not describe).
    Spent,
}

impl fmt::Display for BoundaryRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OtherRun => "the continuation boundary belongs to another run",
            Self::OtherMember => {
                "the continuation boundary belongs to another member than the one this request is routed to"
            }
            Self::NotOffered => "the continuation boundary was not offered to this attempt",
            Self::Spent => "the continuation boundary was already used by an earlier attempt",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    /// Declared, no attempt has been built for it.
    Declared,
    /// Offered to one attempt, toward this member.
    Offered { member: String },
    /// Accepted by the SDK client.
    Claimed,
    /// Used up: by a claim, or by an attempt it does not describe.
    Spent,
}

#[derive(Debug)]
struct Inner {
    id: String,
    run_id: String,
    facts: Vec<BoundaryFact>,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    phase: Phase,
    diagnosis: Option<BoundaryDiagnosis>,
}

/// The declaration of one boundary. Cloning shares the same state.
#[derive(Debug, Clone)]
pub struct SdkBoundary {
    inner: Arc<Inner>,
}

/// A side channel, not part of what a request says: handles never make requests differ (a
/// live request and one restored from storage, which carries none, are the same request).
impl PartialEq for SdkBoundary {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for SdkBoundary {}

impl SdkBoundary {
    /// Declares a boundary of `run_id`. Facts are kept in the order given.
    ///
    /// # Errors
    ///
    /// A [`BoundaryError`] when the declaration is empty or contradicts itself.
    pub fn new(
        id: impl Into<String>,
        run_id: impl Into<String>,
        facts: Vec<BoundaryFact>,
    ) -> Result<Self, BoundaryError> {
        let id = id.into();
        let run_id = run_id.into();
        if id.is_empty() {
            return Err(BoundaryError::EmptyId);
        }
        if run_id.is_empty() {
            return Err(BoundaryError::EmptyRun);
        }
        if facts.is_empty() {
            return Err(BoundaryError::NoFacts);
        }
        for (index, fact) in facts.iter().enumerate() {
            if matches!(fact, BoundaryFact::Member { to } if to.is_empty()) {
                return Err(BoundaryError::EmptyMember);
            }
            if matches!(fact, BoundaryFact::CompletedBatch { calls, .. }
                if calls.is_empty() || calls.iter().any(|call| call.trim().is_empty()))
            {
                return Err(BoundaryError::EmptyBatch);
            }
            for earlier in &facts[..index] {
                let (a, b) = (earlier.kind(), fact.kind());
                let restarts = [BoundaryFactKind::Planned, BoundaryFactKind::Cold];
                // A wait that is still open and a batch that finished are two states of a stop.
                let open_and_done = [BoundaryFactKind::Seal, BoundaryFactKind::CompletedBatch];
                // A restored run's evidence stands alone: no other fact may share its boundary.
                // An unactivated restore stands beside the compaction that follows it and beside
                // the completed batch the run stopped right after applying, or of which nothing
                // proves where the run stopped, nothing else.
                let unactivated = BoundaryFactKind::Unactivated;
                let beside_unactivated = |other: &BoundaryFact| {
                    matches!(
                        other,
                        BoundaryFact::Compaction { .. }
                            | BoundaryFact::CompletedBatch {
                                stopped_at: StopPoint::ToolsApplied | StopPoint::Unknown,
                                ..
                            }
                    )
                };
                // A batch of which nothing is proven is never a restart's.
                let unproven = |other: &BoundaryFact| {
                    matches!(
                        other,
                        BoundaryFact::CompletedBatch {
                            stopped_at: StopPoint::Unknown,
                            ..
                        }
                    )
                };
                if unproven(earlier) && restarts.contains(&b) {
                    return Err(BoundaryError::Conflict(a, b));
                }
                if unproven(fact) && restarts.contains(&a) {
                    return Err(BoundaryError::Conflict(b, a));
                }
                let compaction = BoundaryFactKind::Compaction;
                // A finished run's continuation stands beside its compaction, nothing else.
                let finished = BoundaryFactKind::Finished;
                if a == b
                    || (a == finished && b != compaction)
                    || (b == finished && a != compaction)
                    || a == BoundaryFactKind::Restored
                    || b == BoundaryFactKind::Restored
                    || (a == unactivated && !beside_unactivated(fact))
                    || (b == unactivated && !beside_unactivated(earlier))
                    || (restarts.contains(&a) && restarts.contains(&b))
                    || (open_and_done.contains(&a) && open_and_done.contains(&b))
                {
                    return Err(BoundaryError::Conflict(a, b));
                }
            }
        }
        Ok(Self {
            inner: Arc::new(Inner {
                id,
                run_id,
                facts,
                state: Mutex::new(State {
                    phase: Phase::Declared,
                    diagnosis: None,
                }),
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.inner.id
    }

    #[must_use]
    pub fn run_id(&self) -> &str {
        &self.inner.run_id
    }

    #[must_use]
    pub fn facts(&self) -> &[BoundaryFact] {
        &self.inner.facts
    }

    #[must_use]
    pub fn kinds(&self) -> Vec<BoundaryFactKind> {
        self.inner.facts.iter().map(BoundaryFact::kind).collect()
    }

    /// The member the boundary is declared for, when a member fact names one. Without it the
    /// boundary describes the first attempt, whichever member that goes to.
    #[must_use]
    pub fn member(&self) -> Option<&str> {
        self.inner.facts.iter().find_map(|fact| match fact {
            BoundaryFact::Member { to } => Some(to.as_str()),
            _ => None,
        })
    }

    /// Whether any attempt was built for the boundary (offered, claimed or spent). The
    /// runtime drops a declaration once this holds; before it, the declaration still
    /// waits for the request it describes.
    #[must_use]
    pub fn attempted(&self) -> bool {
        self.state().phase != Phase::Declared
    }

    /// The finding recorded against this boundary, if the SDK client made one.
    #[must_use]
    pub fn diagnosis(&self) -> Option<BoundaryDiagnosis> {
        self.state().diagnosis.clone()
    }

    /// The runtime's side: the attempt a request is now being built for. The first call
    /// ends the `Declared` phase whatever follows, so a later attempt (a fallback to another
    /// member, a retry after a failure) and every later request get `None`. The attempt
    /// itself gets a handle only when it is toward the declared member (if one is named) of
    /// the declared run on the SDK backend.
    #[must_use]
    pub fn offer(&self, run_id: &str, member: &str, sdk_backend: bool) -> Option<Self> {
        let mut state = self.state();
        if state.phase != Phase::Declared {
            return None;
        }
        let describes = sdk_backend
            && !member.is_empty()
            && run_id == self.inner.run_id
            && self.member().is_none_or(|declared| declared == member);
        state.phase = if describes {
            Phase::Offered {
                member: member.to_owned(),
            }
        } else {
            Phase::Spent
        };
        describes.then(|| self.clone())
    }

    /// The SDK client's side: accepts the handle of the request for `run_id` routed to
    /// `member`, once. Whatever the outcome, the boundary cannot be claimed again.
    ///
    /// # Errors
    ///
    /// The [`BoundaryRefusal`] that makes the boundary invalid for this request.
    pub fn claim(
        &self,
        run_id: &str,
        member: Option<&str>,
    ) -> Result<ClaimedBoundary, BoundaryRefusal> {
        let mut state = self.state();
        let offered = match std::mem::replace(&mut state.phase, Phase::Spent) {
            Phase::Offered { member } => member,
            Phase::Declared => {
                state.phase = Phase::Declared;
                return Err(BoundaryRefusal::NotOffered);
            }
            Phase::Claimed | Phase::Spent => return Err(BoundaryRefusal::Spent),
        };
        if run_id != self.inner.run_id {
            return Err(BoundaryRefusal::OtherRun);
        }
        if member != Some(offered.as_str()) {
            return Err(BoundaryRefusal::OtherMember);
        }
        state.phase = Phase::Claimed;
        Ok(ClaimedBoundary {
            boundary: self.clone(),
        })
    }
}

/// A boundary the SDK client accepted for the attempt it is serving.
#[derive(Debug, Clone)]
pub struct ClaimedBoundary {
    boundary: SdkBoundary,
}

impl ClaimedBoundary {
    #[must_use]
    pub fn id(&self) -> &str {
        self.boundary.id()
    }

    #[must_use]
    pub fn facts(&self) -> &[BoundaryFact] {
        self.boundary.facts()
    }

    /// The finding recorded against the boundary, if any.
    #[must_use]
    pub fn diagnosis(&self) -> Option<BoundaryDiagnosis> {
        self.boundary.diagnosis()
    }

    /// The restart's consumed tool evidence, when the boundary carries one that names a change
    /// of build and the old and new effective catalogs. A planned handoff consumes it against
    /// its handoff proof and a cold restart against the clean stop's seal and cold boot proof;
    /// the fact only carries what that consumption recorded, so a restart that consumed nothing
    /// (a default fact) proves no change, planned or cold.
    #[must_use]
    pub fn restart_tool_change(&self) -> Option<&RestartFact> {
        self.facts().iter().find_map(|fact| match fact {
            BoundaryFact::Planned(restart) | BoundaryFact::Cold(restart)
                if restart.effective_catalogs().is_some() =>
            {
                Some(restart)
            }
            _ => None,
        })
    }

    /// The consumed catalog evidence of a run restored without an activation, when the
    /// boundary is exactly that one fact and it names a change of build and the old and new
    /// effective catalogs. The SDK client still holds its token against the record it reads.
    #[must_use]
    pub fn restored_tool_change(&self) -> Option<&RestoredFact> {
        match self.facts() {
            [BoundaryFact::Restored(restored)]
                if restored.restart.effective_catalogs().is_some() =>
            {
                Some(restored)
            }
            _ => None,
        }
    }

    /// Records `finding` against the boundary's restart and returns it. Only the first
    /// finding is kept: it is the one that refused the attempt.
    pub fn diagnose(&self, finding: Finding) -> BoundaryDiagnosis {
        let diagnosis = BoundaryDiagnosis {
            boundary_id: self.boundary.inner.id.clone(),
            run_id: self.boundary.inner.run_id.clone(),
            facts: self.boundary.kinds(),
            finding,
        };
        self.boundary
            .state()
            .diagnosis
            .get_or_insert_with(|| diagnosis.clone())
            .clone()
    }
}

/// The runtime's permission, evaluated once, to send the one request that releases a tool batch
/// the Claude Code CLI rejected (ADR 0048, "Calls outside the catalog"). The provider calls
/// [`Self::reserve`] after it has verified everything it can verify itself and before it writes
/// the release; a `false` writes nothing. Providers never see runtime types: the closure is the
/// whole interface.
///
/// Like [`SdkBoundary`] it is a side channel, not part of what a request says: it never makes two
/// requests differ.
#[derive(Clone)]
pub struct ReleaseFence {
    reserve: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl ReleaseFence {
    pub fn new(reserve: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            reserve: Arc::new(reserve),
        }
    }

    /// Whether the release may be written now. The one place the fence is evaluated.
    #[must_use]
    pub fn reserve(&self) -> bool {
        (self.reserve)()
    }
}

impl fmt::Debug for ReleaseFence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ReleaseFence")
    }
}

impl PartialEq for ReleaseFence {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ReleaseFence {}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact_cold() -> BoundaryFact {
        BoundaryFact::Cold(RestartFact::default())
    }

    fn member(to: &str) -> BoundaryFact {
        BoundaryFact::Member { to: to.into() }
    }

    fn boundary(facts: Vec<BoundaryFact>) -> SdkBoundary {
        SdkBoundary::new("b-1", "run-1", facts).unwrap()
    }

    // Given: declarations that are empty or contradict themselves
    // When: they are built
    // Then: each is refused with the reason, and sound ones keep the facts in order
    #[test]
    fn a_declaration_is_sound_or_refused() {
        assert_eq!(
            SdkBoundary::new("", "run-1", vec![fact_cold()]).unwrap_err(),
            BoundaryError::EmptyId
        );
        assert_eq!(
            SdkBoundary::new("b", "", vec![fact_cold()]).unwrap_err(),
            BoundaryError::EmptyRun
        );
        assert_eq!(
            SdkBoundary::new("b", "r", vec![]).unwrap_err(),
            BoundaryError::NoFacts
        );
        assert_eq!(
            SdkBoundary::new("b", "r", vec![member("")]).unwrap_err(),
            BoundaryError::EmptyMember
        );
        assert_eq!(
            SdkBoundary::new(
                "b",
                "r",
                vec![BoundaryFact::Planned(RestartFact::default()), fact_cold()]
            )
            .unwrap_err(),
            BoundaryError::Conflict(BoundaryFactKind::Planned, BoundaryFactKind::Cold)
        );
        assert_eq!(
            SdkBoundary::new("b", "r", vec![member("a"), member("b")]).unwrap_err(),
            BoundaryError::Conflict(BoundaryFactKind::Member, BoundaryFactKind::Member)
        );
        let sound = boundary(vec![
            fact_cold(),
            BoundaryFact::Seal {
                calls: vec!["call-1".into()],
            },
            BoundaryFact::Compaction {
                checkpoint: "cp-1".into(),
            },
            member("m"),
        ]);
        assert_eq!(
            sound.kinds(),
            [
                BoundaryFactKind::Cold,
                BoundaryFactKind::Seal,
                BoundaryFactKind::Compaction,
                BoundaryFactKind::Member
            ]
        );
        assert_eq!(sound.member(), Some("m"));
        assert_eq!(boundary(vec![fact_cold()]).member(), None);
    }

    // Given: an unactivated restore fact beside each other kind of fact, in both orders
    // When: the declaration is built and, for the ones that stand, claimed
    // Then: only the compaction and a batch stopped right after it was applied, or of which
    //       nothing is proven, may stand beside it, and it proves no tool change of any kind
    #[test]
    fn an_unactivated_restore_stands_only_beside_its_compaction_and_applied_batch() {
        let unactivated = || BoundaryFact::Unactivated {
            restart: RestartFact {
                old_build: Some("a".into()),
                new_build: Some("b".into()),
                ..RestartFact::default()
            },
            evidence: Some("token".into()),
        };
        let compaction = || BoundaryFact::Compaction {
            checkpoint: "cp-1".into(),
        };
        for other in [
            fact_cold(),
            BoundaryFact::Planned(RestartFact::default()),
            BoundaryFact::Seal {
                calls: vec!["call-1".into()],
            },
            BoundaryFact::CompletedBatch {
                calls: vec!["call-1".into()],
                stopped_at: StopPoint::BeforeModelRequest,
            },
            member("m"),
            BoundaryFact::Restored(RestoredFact::default()),
            unactivated(),
        ] {
            let (a, b) = (unactivated().kind(), other.kind());
            for facts in [
                vec![unactivated(), other.clone()],
                vec![other.clone(), unactivated()],
            ] {
                assert!(
                    matches!(
                        SdkBoundary::new("b", "r", facts),
                        Err(BoundaryError::Conflict(..))
                    ),
                    "{a:?} beside {b:?}"
                );
            }
        }
        let applied = || BoundaryFact::CompletedBatch {
            calls: vec!["call-1".into()],
            stopped_at: StopPoint::ToolsApplied,
        };
        let unproven = || BoundaryFact::CompletedBatch {
            calls: vec!["call-1".into()],
            stopped_at: StopPoint::Unknown,
        };
        for restart in [fact_cold(), BoundaryFact::Planned(RestartFact::default())] {
            for facts in [
                vec![unproven(), restart.clone()],
                vec![restart.clone(), unproven()],
            ] {
                assert_eq!(
                    SdkBoundary::new("b", "r", facts).unwrap_err(),
                    BoundaryError::Conflict(BoundaryFactKind::CompletedBatch, restart.kind())
                );
            }
        }
        for facts in [
            vec![unactivated()],
            vec![unactivated(), compaction()],
            vec![compaction(), unactivated()],
            vec![unactivated(), applied()],
            vec![applied(), unactivated()],
            vec![unactivated(), applied(), compaction()],
            vec![compaction(), applied(), unactivated()],
            vec![unactivated(), unproven()],
            vec![unproven(), unactivated()],
            vec![unactivated(), unproven(), compaction()],
            vec![compaction(), unproven(), unactivated()],
        ] {
            let b = boundary(facts);
            assert!(b.kinds().contains(&BoundaryFactKind::Unactivated));
            let claimed = b
                .offer("run-1", "m", true)
                .unwrap()
                .claim("run-1", Some("m"))
                .unwrap();
            assert_eq!(claimed.restart_tool_change(), None);
            assert_eq!(claimed.restored_tool_change(), None);
        }
        assert_eq!(BoundaryFactKind::Unactivated.as_str(), "unactivated");
        assert_eq!(StopPoint::Unknown.as_str(), "unknown");
        // The finding of a batch says what the record holds, not that the results never arrived.
        assert_eq!(
            BoundaryDiagnosis {
                boundary_id: "b".into(),
                run_id: "r".into(),
                facts: vec![BoundaryFactKind::CompletedBatch],
                finding: Finding::CompletedBatch,
            }
            .to_string(),
            "boundary b of r (completed_batch): the session record still waits for a completed tool batch whose results the host holds"
        );
        assert_eq!(
            BoundaryDiagnosis {
                boundary_id: "b".into(),
                run_id: "r".into(),
                facts: vec![BoundaryFactKind::Unactivated, BoundaryFactKind::Compaction],
                finding: Finding::CatalogChanged,
            }
            .to_string(),
            "boundary b of r (unactivated+compaction): the saved session was started with another tool catalog"
        );
    }

    // Given: a boundary offered to the first SDK attempt of its run
    // When: the SDK client claims it, then another attempt tries
    // Then: the first claim works and everything after it finds the boundary spent
    #[test]
    fn a_boundary_serves_one_attempt() {
        let b = boundary(vec![fact_cold()]);
        assert!(!b.attempted());
        let offered = b.offer("run-1", "m", true).expect("the first SDK attempt");
        assert!(b.attempted());
        assert!(b.offer("run-1", "m", true).is_none(), "no second offer");
        let claimed = offered.claim("run-1", Some("m")).unwrap();
        assert_eq!(claimed.id(), "b-1");
        assert_eq!(
            offered.claim("run-1", Some("m")).unwrap_err(),
            BoundaryRefusal::Spent
        );
    }

    // Given: a boundary declared for member A
    // When: the first attempt goes to member B (a fallback, or a switch that moved on)
    // Then: B gets nothing and the boundary is spent, so a later attempt toward A gets nothing
    #[test]
    fn another_member_neither_receives_nor_keeps_it() {
        let b = boundary(vec![member("a")]);
        assert!(b.offer("run-1", "b", true).is_none());
        assert!(b.attempted());
        assert!(b.offer("run-1", "a", true).is_none());
    }

    // Given: a boundary that names no member
    // When: the first attempt is on a non-SDK backend and a fallback is on the SDK
    // Then: the failed first attempt spent it; the fallback carries nothing
    #[test]
    fn a_failed_first_attempt_spends_it_even_off_the_sdk_backend() {
        let b = boundary(vec![fact_cold()]);
        assert!(b.offer("run-1", "native", false).is_none());
        assert!(b.offer("run-1", "sdk", true).is_none());
    }

    // Given: an unproven member, an empty identity, or another run
    // When: it is offered
    // Then: nothing is handed out
    #[test]
    fn an_offer_needs_the_run_and_a_member() {
        assert!(
            boundary(vec![fact_cold()])
                .offer("run-1", "", true)
                .is_none()
        );
        assert!(
            boundary(vec![fact_cold()])
                .offer("run-2", "m", true)
                .is_none()
        );
    }

    // Given: restart facts (planned and cold): the consumed evidence of a change of build, one of
    // a run that stayed on its build, and ones with something unnamed or empty
    // When: the boundary is claimed and asked for the restart tool change
    // Then: only a restart fact that names both builds (different), both catalogs and both
    // effective digests proves it, planned or cold alike; a fact that consumed nothing and a
    // seal prove nothing
    #[test]
    fn only_a_restart_fact_of_another_build_proves_a_tool_change() {
        let evidence = |old: &str, new: &str| RestartFact {
            old_build: Some(old.into()),
            new_build: Some(new.into()),
            old_catalog: Some("fp-old".into()),
            new_catalog: Some("fp-new".into()),
            old_effective: Some("eff-old".into()),
            new_effective: Some("eff-new".into()),
        };
        let claimed = |fact: BoundaryFact| {
            let b = boundary(vec![fact]);
            b.offer("run-1", "m", true)
                .unwrap()
                .claim("run-1", Some("m"))
                .unwrap()
        };
        for fact in [
            BoundaryFact::Planned(evidence("a", "b")),
            BoundaryFact::Cold(evidence("a", "b")),
        ] {
            assert_eq!(
                claimed(fact.clone()).restart_tool_change(),
                Some(&evidence("a", "b")),
                "another build, both catalogs named: {fact:?}"
            );
        }
        assert_eq!(
            evidence("a", "b").effective_catalogs(),
            Some(("eff-old", "eff-new"))
        );
        for fact in [
            BoundaryFact::Planned(evidence("a", "a")),
            BoundaryFact::Cold(evidence("a", "a")),
            BoundaryFact::Cold(RestartFact::default()),
            BoundaryFact::Cold(RestartFact {
                new_effective: None,
                ..evidence("a", "b")
            }),
            BoundaryFact::Planned(RestartFact::default()),
            BoundaryFact::Planned(RestartFact {
                old_catalog: None,
                ..evidence("a", "b")
            }),
            BoundaryFact::Planned(RestartFact {
                new_build: None,
                ..evidence("a", "b")
            }),
            BoundaryFact::Planned(RestartFact {
                old_effective: None,
                ..evidence("a", "b")
            }),
            BoundaryFact::Planned(RestartFact {
                new_effective: Some(String::new()),
                ..evidence("a", "b")
            }),
            BoundaryFact::Planned(RestartFact {
                new_catalog: Some(String::new()),
                ..evidence("a", "b")
            }),
            BoundaryFact::Planned(RestartFact {
                old_build: Some(String::new()),
                ..evidence("a", "b")
            }),
            BoundaryFact::Planned(RestartFact {
                old_build: Some("  \n".into()),
                ..evidence("a", "b")
            }),
            BoundaryFact::Planned(RestartFact {
                new_catalog: Some(" ".into()),
                ..evidence("a", "b")
            }),
            BoundaryFact::Planned(RestartFact {
                old_effective: Some("\t".into()),
                ..evidence("a", "b")
            }),
            BoundaryFact::Seal {
                calls: vec!["call-1".into()],
            },
        ] {
            assert_eq!(
                claimed(fact.clone()).restart_tool_change(),
                None,
                "{fact:?}"
            );
        }
    }

    // Given: a boundary that was never offered, or offered toward one member
    // When: the SDK client claims it for another run or member, or with no member
    // Then: it is refused with the matching reason
    #[test]
    fn a_claim_checks_what_was_offered() {
        let b = boundary(vec![fact_cold()]);
        assert_eq!(
            b.claim("run-1", Some("m")).unwrap_err(),
            BoundaryRefusal::NotOffered
        );
        assert!(
            !b.attempted(),
            "a refused claim of an unoffered boundary changes nothing"
        );
        for (run, member, expected) in [
            ("run-2", Some("m"), BoundaryRefusal::OtherRun),
            ("run-1", Some("n"), BoundaryRefusal::OtherMember),
            ("run-1", None, BoundaryRefusal::OtherMember),
        ] {
            let b = boundary(vec![fact_cold()]);
            let offered = b.offer("run-1", "m", true).unwrap();
            assert_eq!(offered.claim(run, member).unwrap_err(), expected);
            assert_eq!(
                offered.claim("run-1", Some("m")).unwrap_err(),
                BoundaryRefusal::Spent,
                "a refused claim spends it"
            );
        }
    }

    // Given: a claimed boundary
    // When: two findings are made
    // Then: the first is kept, tied to the boundary id, its run and its facts
    #[test]
    fn a_finding_is_tied_to_its_restart() {
        let b = boundary(vec![fact_cold(), BoundaryFact::Seal { calls: vec![] }]);
        let claimed = b
            .offer("run-1", "m", true)
            .unwrap()
            .claim("run-1", Some("m"))
            .unwrap();
        assert_eq!(b.diagnosis(), None);
        let first = claimed.diagnose(Finding::CopyMissing);
        claimed.diagnose(Finding::VersionDifference(vec![VersionField::Node]));
        assert_eq!(b.diagnosis(), Some(first.clone()));
        assert_eq!(first.boundary_id, "b-1");
        assert_eq!(first.run_id, "run-1");
        assert_eq!(
            first.facts,
            [BoundaryFactKind::Cold, BoundaryFactKind::Seal]
        );
        assert_eq!(
            first.to_string(),
            "boundary b-1 of run-1 (cold+seal): the session copy is missing"
        );
    }

    // Given: a boundary of a planned restart, diagnosed with each way a copy cannot be trusted
    // When: the diagnosis is shown
    // Then: it names the fault, in the words its recorded string uses
    #[test]
    fn an_untrusted_copy_is_shown_with_its_fault() {
        for (fault, shown) in [
            (CopyFault::Unreadable, "unreadable"),
            (CopyFault::TailMissing, "tail_missing"),
            (CopyFault::ContentAltered, "content_altered"),
            (CopyFault::OpaqueMismatch, "opaque_mismatch"),
        ] {
            let b = boundary(vec![BoundaryFact::Planned(RestartFact::default())]);
            let claimed = b
                .offer("run-1", "m", true)
                .unwrap()
                .claim("run-1", Some("m"))
                .unwrap();
            let diagnosis = claimed.diagnose(Finding::CopyDiverged(fault));
            assert_eq!(
                diagnosis.to_string(),
                format!(
                    "boundary b-1 of run-1 (planned): the session copy cannot be trusted ({shown})"
                )
            );
        }
    }

    fn restored_of(old: &str, new: &str) -> RestoredFact {
        RestoredFact {
            restart: RestartFact {
                old_build: Some(old.into()),
                new_build: Some(new.into()),
                old_catalog: Some("fp-old".into()),
                new_catalog: Some("fp-new".into()),
                old_effective: Some("eff-old".into()),
                new_effective: Some("eff-new".into()),
            },
            evidence: "token".into(),
        }
    }

    // Given: a restored run's evidence fact, alone and beside every other kind of fact (in both
    //        orders), and twice
    // When: a boundary is declared
    // Then: it is sound only alone; beside anything it is a conflict that names both kinds
    #[test]
    fn a_restored_fact_stands_alone() {
        let restored = BoundaryFact::Restored(restored_of("a", "b"));
        assert!(SdkBoundary::new("b-1", "run-1", vec![restored.clone()]).is_ok());
        let others = [
            BoundaryFact::Planned(RestartFact::default()),
            fact_cold(),
            BoundaryFact::Seal {
                calls: vec!["c".into()],
            },
            BoundaryFact::CompletedBatch {
                calls: vec!["c".into()],
                stopped_at: StopPoint::ToolsApplied,
            },
            BoundaryFact::Compaction {
                checkpoint: "ckpt".into(),
            },
            member("m"),
            restored.clone(),
        ];
        for other in others {
            for facts in [
                vec![restored.clone(), other.clone()],
                vec![other.clone(), restored.clone()],
            ] {
                assert!(
                    matches!(
                        SdkBoundary::new("b-1", "run-1", facts.clone()),
                        Err(BoundaryError::Conflict(..))
                    ),
                    "{facts:?}"
                );
            }
        }
    }

    // Given: boundaries that carry a restored fact alone, one that names no change of build, and
    //        a restart's fact
    // When: each asks for its restored and its restart tool evidence
    // Then: only the alone-and-complete restored fact answers the first, and a restored fact never
    //       answers the second (a restart's proof is the planned or cold fact's alone)
    #[test]
    fn a_restored_fact_is_read_as_restored_evidence_only() {
        let claimed = |fact: BoundaryFact| {
            boundary(vec![fact])
                .offer("run-1", "m", true)
                .unwrap()
                .claim("run-1", Some("m"))
                .unwrap()
        };
        let restored = restored_of("a", "b");
        let proven = claimed(BoundaryFact::Restored(restored.clone()));
        assert_eq!(proven.restored_tool_change(), Some(&restored));
        assert_eq!(proven.restart_tool_change(), None);
        for unproven in [
            restored_of("a", "a"),
            RestoredFact::default(),
            RestoredFact {
                restart: RestartFact {
                    new_effective: None,
                    ..restored.restart.clone()
                },
                ..restored.clone()
            },
        ] {
            assert_eq!(
                claimed(BoundaryFact::Restored(unproven)).restored_tool_change(),
                None
            );
        }
        let restart = claimed(BoundaryFact::Planned(restored.restart.clone()));
        assert_eq!(restart.restored_tool_change(), None);
        assert!(restart.restart_tool_change().is_some());
    }
}
