//! The host's binding of a run to its SDK session, and the SDK's transcript copy it
//! protects (ADR 0048, decision 1; PR 1B-b1).
//!
//! The host's conversation is the record; the SDK transcript under `config/` is a copy
//! the host may resume from, never a command to replay a tool and never evidence of an
//! earlier permission. Each finished host step rewrites `binding.json` next to the
//! copy: which run, profile and account it belongs to, the SDK session, the versions
//! that wrote it, and the last position both sides agreed on, with a fingerprint of
//! each. A resume is allowed only when all of it still matches. Everything here is
//! pure file and string work, so every refusal is unit-testable.
//!
//! A record that cannot be matched is refused for that one run, with the reason and a
//! way out ([`Refusal`]); it never stops another run's record from loading.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use super::protocol::PROTOCOL_VERSION;
use crate::Message;

/// Raised whenever the file changes. A record of another format is refused, not
/// migrated (pre-v1 compatibility policy).
pub(super) const BINDING_FORMAT: u32 = 2;
pub(super) const BINDING_FILE: &str = "binding.json";

/// What one read of the session record's file saw, apart from whether the bytes parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Seen {
    /// No such file.
    Absent,
    /// The digest of the bytes that were read.
    Bytes([u8; 32]),
    /// The file is there and could not be read.
    Unreadable,
}

/// Who wrote the session: a resume under any other SDK, Claude Code or Node version could
/// change what the SDK reads back, so it is refused. `protocol` is the frame format
/// between the core and its bridge: it says nothing about the transcript copy, so a
/// record written under another protocol still resumes (the bridge that is started is
/// held to the current one at its handshake), and the next save records the current one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Versions {
    pub protocol: u32,
    pub sdk: String,
    pub claude_code: String,
    pub node: String,
}

impl Versions {
    /// Whether the record leaves out a version that decides what its transcript copy holds.
    fn unrecorded(&self) -> bool {
        [&self.sdk, &self.claude_code, &self.node]
            .iter()
            .any(|version| version.trim().is_empty())
    }

    /// The versions that decide what a transcript copy holds, without the frame protocol.
    fn same_transcript_writer(&self, other: &Self) -> bool {
        (&self.sdk, &self.claude_code, &self.node) == (&other.sdk, &other.claude_code, &other.node)
    }

    /// The parts of the transcript writer that differ from `now`: the ones that refuse a
    /// resume. The frame protocol is not one of them.
    pub(super) fn differs_from(&self, now: &Self) -> Vec<crate::sdk_boundary::VersionField> {
        use crate::sdk_boundary::VersionField as Field;
        [
            (Field::Sdk, self.sdk != now.sdk),
            (Field::ClaudeCode, self.claude_code != now.claude_code),
            (Field::Node, self.node != now.node),
        ]
        .into_iter()
        .filter_map(|(field, differs)| differs.then_some(field))
        .collect()
    }

    pub(super) fn of(bundle: &super::bundle::BridgeBundle) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            sdk: bundle.sdk_version().to_owned(),
            claude_code: bundle.claude_code_version().to_owned(),
            node: bundle.node_version().to_owned(),
        }
    }
}

/// The host's side of the agreement: how many conversation messages (without the
/// instructions) were confirmed, and a digest of everything they say (text, tool names,
/// call IDs and arguments, results, images).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HostPosition {
    pub messages: usize,
    pub fingerprint: String,
}

/// The SDK's side: the conversation its transcript holds. `fingerprint` covers every user and
/// assistant entry with its content and identity, in order, so a missing, altered or
/// appended entry changes it; the count and last ID are for the message shown to the user.
///
/// The remaining fields say *where* a copy that is not the confirmed one went wrong, so the
/// restore judgement can tell a lost tail from an altered entry from a different opaque
/// block ([`Cause`]); they never loosen the comparison, which is of the whole position.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(super) struct SdkPosition {
    pub assistant_messages: u64,
    pub last_assistant_id: Option<String>,
    pub fingerprint: String,
    /// User and assistant entries of the transcript.
    pub entries: u64,
    /// Content blocks the last assistant message holds (one transcript line each).
    pub last_blocks: u64,
    /// Digest of the opaque provider blocks (`thinking`, `redacted_thinking`) in file order.
    pub opaque: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Binding {
    pub format: u32,
    pub run_id: String,
    pub profile: String,
    /// A non-secret identifier of the account the session ran under.
    pub account: String,
    pub session_id: String,
    pub versions: Versions,
    pub model: String,
    pub system_digest: String,
    pub catalog_digest: String,
    pub max_output_tokens: Option<u64>,
    pub effort: Option<String>,
    pub host: HostPosition,
    /// The SDK's confirmed position. `None` when none was confirmed at the step this record
    /// was written at: a tool batch is open (the transcript is still being written) or the
    /// transcript did not yet hold the whole of the response the host confirmed. Such a
    /// record is never resumed.
    pub sdk: Option<SdkPosition>,
    /// Calls of the last assistant batch the host had not answered. They were held
    /// inside a process that is gone: the host's outcome-unknown handling owns them.
    pub pending: Vec<String>,
    pub turns: u64,
    /// The core process that owns the session. A core that is gone owns nothing.
    pub holder: u32,
    /// The latest boundary this session was continued through, kept by every later save. A
    /// record without one (every record before this field) is read as having none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<Transition>,
    /// The session's own directory under the run's `stage/`, for a session that took the run
    /// over at a summary boundary (its transcript copy is `stage/<home>/config`). A record
    /// without one has its copy in the run's own `config/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// The boundary's first request is still owed, or it started and the host has not yet
    /// confirmed its answer in canonical history. An SDK-side response alone cannot clear it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting: Option<super::intent::Awaiting>,
    /// A normal turn of a session with a confirmed SDK position was recorded here durably before
    /// anything of it was written to the session, and no save has confirmed its answer since.
    /// Whether the model received the turn is then unknown: the record is never resumed in place
    /// and never offered to a summary continuation (the input would be sent again). A record
    /// without one (every record before this field) is read as having none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight: Option<InFlight>,
    /// What the runtime recorded of the tool catalog the live session that wrote this record was
    /// last sent, once that session had a request answered (see [`CatalogEvidence`]). A session
    /// that was just opened from a record writes none, whatever the record it resumed held. A
    /// record without one (every record before this field) is read as having none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_evidence: Option<CatalogEvidence>,
}

/// The runtime's evidence of the tool catalog the session was last sent: opaque to this module
/// except for the identity it is held against. It is added only after a request of the live
/// session was answered, by the runtime that sent it (see `attach_catalog_evidence`), never
/// carried over from a record the session resumed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CatalogEvidence {
    /// [`Binding::catalog_digest`] of the catalog the body describes.
    pub catalog_digest: String,
    /// The runtime's key of what the body was made under (build and stable request context): a
    /// session whose key is the same needs no new evidence.
    pub key: String,
    /// The runtime's own record of the catalog, never read here.
    pub body: serde_json::Value,
}

impl Binding {
    /// The token of this very record: a digest of the whole of it, so that a runtime's claim
    /// derived from a record is honoured only for a record that still is that one (the same
    /// session, position, holder and evidence).
    pub(super) fn token(&self) -> String {
        let value = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        super::convert::digest(&["binding-token-v1", &super::convert::canonical(&value)])
    }

    /// The record holds no turn that may have reached the model, no first request still owed or
    /// not yet answered on the host, and no unanswered call, and it confirms an SDK position.
    /// `judge` already refuses most of these before it reads the transcript; a copy-only host
    /// summary asks for them itself, so that it never depends on the order of that judgement.
    pub(super) fn holds_nothing_unfinished(&self) -> bool {
        self.in_flight.is_none()
            && self.awaiting.is_none()
            && self.pending.is_empty()
            && self.sdk.is_some()
    }

    /// The confirmed SDK position is one a transcript copy was written from: digests of the
    /// shape every position is saved with (the catalog's included), a last assistant ID that is
    /// named and not empty, and at least one assistant message among the entries. `judge` only
    /// looks that the digests are not blank, so a copy-only host summary holds the position to the
    /// form itself before it trusts the comparison of the copy against it.
    pub(super) fn sdk_position_well_formed(&self) -> bool {
        use super::convert::is_catalog_digest;
        self.sdk.as_ref().is_some_and(|sdk| {
            is_catalog_digest(&sdk.fingerprint)
                && is_catalog_digest(&sdk.opaque)
                && is_catalog_digest(&self.catalog_digest)
                && sdk
                    .last_assistant_id
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
                && sdk.assistant_messages > 0
                && sdk.entries >= sdk.assistant_messages
        })
    }

    /// The change of catalog a runtime's restored fact proves for this record: the fact's token
    /// is the token of this very record, and the old catalog it names is the one this record's
    /// session was sent. Anything else (another session, position, holder or evidence, or another
    /// old catalog) proves nothing.
    pub(super) fn restored_change<'a>(
        &self,
        restored: &'a crate::sdk_boundary::RestoredFact,
    ) -> Option<&'a crate::sdk_boundary::RestartFact> {
        let (old, _) = restored.restart.effective_catalogs()?;
        (restored.evidence == self.token() && old == self.catalog_digest)
            .then_some(&restored.restart)
    }
}

/// A turn written to the session whose answer no save has confirmed (see [`Binding::in_flight`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct InFlight {
    /// The session's turn counter the turn was sent under.
    pub turn: u64,
}

/// How a session was continued across a boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Method {
    /// The same SDK session resumed with the current system prompt and tool catalog in place of
    /// the ones saved in its transcript copy (`snapshot: false`).
    ResumeCurrentCatalog,
    /// The same SDK session resumed for another role-chain member of the same profile and account
    /// (b2 plan P1): started with that member's model, generation settings and frozen instructions
    /// in place of the saved ones, on the confirmed copy of a completed turn. No `/model`
    /// command is ever written into the transcript.
    ResumeNewMember,
    /// A new session on a new ID that took the run over after the host replaced its history
    /// once with a checkpoint (ADR 0048 b2, host-summary boundary). The old session's ID is in
    /// [`Transition::replaced`].
    HostSummary,
}

impl Method {
    /// Whether a session continued this way must be handed the current system prompt (and tool
    /// catalog) at every later resume: its copy may still hold the ones it was resumed away from.
    /// A host-summary session started with the current ones, so its copy holds them.
    const fn holds_current_system(self) -> bool {
        matches!(self, Self::ResumeCurrentCatalog | Self::ResumeNewMember)
    }
}

/// What a boundary changed and where, recorded when it was crossed. The session ID is the
/// same before and after: nothing about this method replaces the session or its history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Transition {
    pub boundary_id: String,
    pub method: Method,
    /// The kinds of the boundary's facts (`planned`, ...).
    pub reasons: Vec<String>,
    pub old_build: Option<String>,
    pub new_build: Option<String>,
    /// The runtime's fingerprints of the compiled catalogs, as its consumed evidence names them.
    pub old_catalog: Option<String>,
    pub new_catalog: Option<String>,
    /// The digests of the catalog the session was sent with, before and after.
    pub old_catalog_digest: String,
    pub new_catalog_digest: String,
    pub session_id: String,
    pub host_messages: usize,
    pub sdk_entries: Option<u64>,
    /// The role-chain member the session moved to (an opaque routing identity), for a member
    /// switch. A record written before this field reads as none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    /// The model before and after a member switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_model: Option<String>,
    /// The digests of the instructions the session was sent with, before and after a member
    /// switch (the member's frozen family baseline and model preset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_system_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_system_digest: Option<String>,
    /// The session this one replaced and the checkpoint it was started from
    /// ([`Method::HostSummary`] only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    /// What the restart found that no same-session resume could carry (`copy_missing`,
    /// `version_difference:sdk,node`), for a restart's host summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<String>,
}

/// Why a record is not resumed in place. Each case a restore can meet is its own variant, so
/// what the host does next (resume, a summary continuation once one is connected, or a
/// refusal that stays) never depends on the wording of a reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Cause {
    /// The record names no SDK, Claude Code or Node version, so it cannot be told to differ.
    VersionUnrecorded,
    /// The record names no session.
    SessionUnrecorded,
    /// The record file exists but cannot be read (an I/O error, not an absent file).
    RecordUnreadable,
    RecordUnparsable,
    OtherFormat,
    OtherRun,
    /// A core that is still running owns the session.
    ForeignHolder,
    ProfileChanged,
    AccountChanged,
    /// Only the tool catalog differs, and nothing proves why (a restart's consumed evidence
    /// would): a resumed Claude Code would keep the saved catalog.
    CatalogChanged,
    /// The model, instructions, output limit or reasoning effort differ.
    SettingsChanged,
    /// T4, first route: the run has history and no record at all (a fork, or a run that came
    /// from another backend). Nothing proves who wrote that history.
    NoRecord,
    /// T4, second route: the record is sound but the host went on past it with input the
    /// session did not produce (another profile's turns).
    UntrustedTail,
    /// The host history is shorter than the position the record confirmed.
    HostBehindRecord,
    /// The host history no longer matches what the record confirmed.
    HostHistoryChanged,
    /// The run stopped sealed on a tool wait that the host still holds open
    /// (`results_confirmed: false`), or whose results it has since confirmed.
    SealedWait {
        results_confirmed: bool,
    },
    /// Calls of the last step have no result on the host (or only some): the host's
    /// outcome-unknown handling owns them.
    OutcomeUnknown,
    /// The boundary's first request had started when the core stopped, and nothing says whether
    /// the model received it.
    FirstRequestUnknown,
    /// The record names a session that was started for the boundary's first request and not
    /// sent it: it is started again by the request itself, never resumed.
    AwaitingFirstRequest,
    /// A normal turn was recorded as about to be written to the session and no save confirmed its
    /// answer: nothing says whether the model received it, so it is neither resumed nor sent
    /// again (a summary would send it to a new session).
    RequestUnknown,
    /// The host's results do not line up with the batch the record names.
    BatchMismatch(BatchFault),
    /// No unanswered call and no confirmed SDK position either: nothing explains it.
    UnexplainedNoSdk,
    /// An unbound transcript position cannot authorize host-authored recovery.
    SdkPositionUnrecorded,
    /// The transcript copy exists but cannot be read (an I/O error or a damaged file).
    CopyUnreadable,
    /// The copy ends before the confirmed position: a lost tail.
    TailMissing,
    /// The copy holds entries after the confirmed position.
    TailAppended,
    /// The copy has the same shape as the confirmed one with other content (the same IDs).
    ContentAltered,
    /// The copy's opaque provider blocks (thinking) are not the confirmed ones.
    OpaqueMismatch,
    /// A case a summary continuation could carry once it is connected. Until then the run is
    /// refused like any other.
    Candidate(Candidate),
    /// More than one thing differs (or a candidate came with something that is not one).
    Composite(Vec<Cause>),
}

/// A restore a host-authored summary could continue (ADR 0048; b2 plan §1). Identifying it is
/// all this build does: the run is refused, with nothing sent and nothing dispatched again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub reason: Reason,
    /// The tool catalog differs as well. Whether that is independently proven is for the
    /// boundary of the continuation to say, not for this judgement.
    pub catalog_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Reason {
    /// The record exists, its transcript copy is truly absent.
    CopyMissing,
    /// The copy was written by another SDK, Claude Code or Node.
    VersionDifference(Vec<crate::sdk_boundary::VersionField>),
    /// The host holds every result of the last tool batch; the SDK session never received them.
    CompletedBatch,
}

/// How the host's results fail to be the answer to the batch the record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BatchFault {
    /// The unanswered calls are not, in order, the calls of the assistant step the record ends at.
    NotLastBatch,
    /// The record confirms an SDK position while naming unanswered calls.
    SdkPositionWithPending,
    /// A result sits after other user input: the results do not run on from the batch.
    ResultsNotAdjacent,
    /// A result carries no content at all, which a finished call never does.
    ResultEmpty,
    /// A result answers a call that is not in the batch.
    ResultsForeign,
    ResultsDuplicated,
    /// Every call is answered, in another order than the batch's.
    ResultsReordered,
    /// The host history after the batch holds something an SDK session did not produce.
    NotUserInput,
}

impl BatchFault {
    const fn describe(self) -> &'static str {
        match self {
            Self::NotLastBatch => {
                "the unanswered calls are not the calls of the step the record ends at"
            }
            Self::SdkPositionWithPending => {
                "the record confirms an SDK position while naming unanswered calls"
            }
            Self::ResultsNotAdjacent => {
                "a result comes after other user input, not straight after the batch"
            }
            Self::ResultEmpty => "a result has no content",
            Self::ResultsForeign => "a result answers a call that is not in the batch",
            Self::ResultsDuplicated => "a call of the batch was answered twice",
            Self::ResultsReordered => "the results are not in the order of the batch",
            Self::NotUserInput => "the history after the batch is not user input",
        }
    }
}

impl Cause {
    /// Whether a summary continuation could carry this once it is connected.
    pub(super) const fn is_candidate(&self) -> bool {
        matches!(self, Self::Candidate(_))
    }

    /// How the copy cannot be trusted, for the causes a restart's host summary replaces a record
    /// for. A copy that holds entries after the confirmed position ([`Self::TailAppended`]) is
    /// not one of them: the host does not know that output.
    const fn copy_fault(&self) -> Option<crate::sdk_boundary::CopyFault> {
        use crate::sdk_boundary::CopyFault;
        match self {
            Self::CopyUnreadable => Some(CopyFault::Unreadable),
            Self::TailMissing => Some(CopyFault::TailMissing),
            Self::ContentAltered => Some(CopyFault::ContentAltered),
            Self::OpaqueMismatch => Some(CopyFault::OpaqueMismatch),
            _ => None,
        }
    }

    /// A difference that says nothing about the copy, so the copy is still held to the position:
    /// a catalog change, or another writer's version (whose copy a summary does not trust unread).
    fn is_copy_neutral(&self) -> bool {
        matches!(
            self,
            Self::CatalogChanged
                | Self::Candidate(Candidate {
                    reason: Reason::VersionDifference(_),
                    ..
                })
        )
    }
}

/// Why a record cannot be resumed, and what the user can do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refusal {
    pub reason: String,
    pub recovery: &'static str,
    pub cause: Cause,
}

impl Refusal {
    /// What the refusal found, when it is one a boundary reports against its restart.
    pub(super) fn finding(&self) -> Option<crate::sdk_boundary::Finding> {
        use crate::sdk_boundary::Finding;
        let Cause::Candidate(candidate) = &self.cause else {
            return None;
        };
        Some(match &candidate.reason {
            Reason::CopyMissing => Finding::CopyMissing,
            Reason::VersionDifference(fields) => Finding::VersionDifference(fields.clone()),
            Reason::CompletedBatch => Finding::CompletedBatch,
        })
    }
}

impl Refusal {
    /// The one finding a restart's host summary may replace a record for: the transcript copy is
    /// truly absent, or another SDK, Claude Code or Node wrote it, and nothing else differs. A
    /// differing tool catalog is nothing else only when the saved catalog can be identified
    /// (`catalog_known`: the same restart proves the change, or the record names a well-formed
    /// digest): the new session starts with the current catalog either way.
    pub(super) fn restart_finding(
        &self,
        catalog_known: bool,
    ) -> Option<crate::sdk_boundary::Finding> {
        use crate::sdk_boundary::Finding;
        let Cause::Candidate(candidate) = &self.cause else {
            return None;
        };
        if candidate.catalog_changed && !catalog_known {
            return None;
        }
        match &candidate.reason {
            Reason::CopyMissing => Some(Finding::CopyMissing),
            Reason::VersionDifference(fields) => Some(Finding::VersionDifference(fields.clone())),
            Reason::CompletedBatch => None,
        }
    }
}

impl Refusal {
    /// The finding a restart's host summary replaces a record for when only the transcript copy
    /// cannot be trusted (unreadable, a lost tail, other content or other opaque blocks): exactly
    /// that cause, or that cause beside a differing tool catalog whose saved side can be
    /// identified (`catalog_known`, see [`Self::restart_finding`]). Another writer's version, any
    /// other difference and a copy that is longer than the confirmed position stay refusals. The
    /// caller holds the rest of the record to the conditions of a summary (see
    /// [`Binding::holds_nothing_unfinished`] and [`Binding::sdk_position_well_formed`]).
    pub(super) fn copy_finding(&self, catalog_known: bool) -> Option<crate::sdk_boundary::Finding> {
        let fault = match &self.cause {
            Cause::Composite(causes) => match causes.as_slice() {
                [Cause::CatalogChanged, other] | [other, Cause::CatalogChanged]
                    if catalog_known =>
                {
                    other.copy_fault()
                }
                _ => None,
            },
            cause => cause.copy_fault(),
        }?;
        Some(crate::sdk_boundary::Finding::CopyDiverged(fault))
    }
}

impl Refusal {
    /// The finding a restart's summary replaces a record for when the host names a completed
    /// tool batch the session never received (b2 plan, U3): exactly that candidate, whose open
    /// calls are the host's batch in the host's order, and beside a differing tool catalog only
    /// when the saved catalog can be identified (`catalog_known`, see [`Self::restart_finding`]).
    pub(super) fn completed_batch_finding(
        &self,
        pending: &[String],
        calls: &[String],
        catalog_known: bool,
    ) -> Option<crate::sdk_boundary::Finding> {
        let Cause::Candidate(candidate) = &self.cause else {
            return None;
        };
        if pending != calls
            || candidate.reason != Reason::CompletedBatch
            || (candidate.catalog_changed && !catalog_known)
        {
            return None;
        }
        Some(crate::sdk_boundary::Finding::CompletedBatch)
    }
}

impl Refusal {
    /// The finding a host summary replaces a record for when the tool catalog is the only
    /// difference: the refusal is exactly [`Cause::CatalogChanged`] (a copy-neutral difference,
    /// so the copy is already held to the confirmed position) and the saved catalog can be
    /// identified (`catalog_known`). Only a change nothing proves comes here: a proven one
    /// resumes the same session. The new session starts with the current catalog.
    pub(super) fn catalog_finding(
        &self,
        catalog_known: bool,
    ) -> Option<crate::sdk_boundary::Finding> {
        (catalog_known && self.cause == Cause::CatalogChanged)
            .then_some(crate::sdk_boundary::Finding::CatalogChanged)
    }
}

impl Refusal {
    /// Whether the record is the stopped session of a sealed tool wait whose results the host
    /// holds, which a restart's summary replaces: the seal alone, or the seal beside a differing
    /// tool catalog whose saved side can be identified (`catalog_known`, see
    /// [`Self::restart_finding`]). The new session starts with the current catalog either way.
    /// Any other difference beside the seal stays a refusal.
    pub(super) fn is_confirmed_sealed_wait(&self, catalog_known: bool) -> bool {
        const CONFIRMED: Cause = Cause::SealedWait {
            results_confirmed: true,
        };
        match &self.cause {
            Cause::SealedWait {
                results_confirmed: true,
            } => true,
            Cause::Composite(causes) => {
                catalog_known
                    && matches!(
                        causes.as_slice(),
                        [Cause::CatalogChanged, sealed] | [sealed, Cause::CatalogChanged]
                            if *sealed == CONFIRMED
                    )
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} Recovery: {}", self.reason, self.recovery)
    }
}

const RECOVER_NEW_RUN: &str = "this run cannot continue on the Claude Agent SDK backend in this build (structured reseeding comes later); start a new run or thread. No tool was run again.";
const RECOVER_VERSION: &str = "run it under the build and bundle that started it, or start a new run or thread; no session is handed to another version or account.";
const RECOVER_OWNER: &str = "stop the other core that holds this run, or wait for it to finish; the record is left as it is.";
const RECOVER_OUTCOME: &str = "the unanswered tool calls stay with the host's outcome-unknown record and are not dispatched again; start a new run or thread to continue the work.";
const RECOVER_FIRST_REQUEST: &str = "the record is left as it is and nothing is sent again; start a new run or thread to continue the work. The checkpoint stays committed and no tool was run again.";
const RECOVER_REQUEST: &str = "the record is left as it is and nothing is sent again; start a new run or thread to continue the work. No tool was run again.";
const RECOVER_COMPLETED: &str =
    "a host summary continues it only where the host can show they were never returned.";

fn refuse(cause: Cause, reason: impl Into<String>, recovery: &'static str) -> Refusal {
    Refusal {
        reason: reason.into(),
        recovery,
        cause,
    }
}

fn candidate(reason: Reason, text: impl Into<String>, recovery: &'static str) -> Refusal {
    refuse(
        Cause::Candidate(Candidate {
            reason,
            catalog_changed: false,
        }),
        text,
        recovery,
    )
}

/// What a resume is checked against: the request and the build serving it.
pub(super) struct Current<'a> {
    pub run_id: &'a str,
    pub profile: &'a str,
    pub account: &'a str,
    pub versions: &'a Versions,
    pub model: &'a str,
    pub system_digest: &'a str,
    pub catalog_digest: &'a str,
    pub max_output_tokens: Option<u64>,
    pub effort: Option<&'a str>,
    pub own_pid: u32,
    /// Whether the process `holder` still exists.
    pub holder_alive: &'a (dyn Fn(u32) -> bool + Sync),
}

/// What the host holds that the record is judged against.
pub(super) struct Evidence<'a> {
    /// The host conversation (without the instructions), including this request's input.
    pub conversation: &'a [&'a Message],
    /// The calls of the request boundary's seal fact, when the restart declared one.
    pub seal: Option<&'a [String]>,
    /// The request's boundary carries a restart's (planned or cold) consumed tool evidence:
    /// another build ran the run's last step, and the evidence names the effective catalog of
    /// that step and the one this request is to send. Only a record and a request that are
    /// those two catalogs have their difference explained (see [`Resume::catalog_changed`]).
    pub catalog_change: Option<CatalogChange<'a>>,
    /// The request's boundary names a move to another role-chain member of this profile (the
    /// runtime's member fact, claimed for exactly this request and member). Only with it is a
    /// differing model, instruction text, output limit or reasoning effort the member's own
    /// settings rather than a change nothing explains; the copy is still held to the confirmed
    /// position.
    pub member_switch: bool,
}

/// The old and new effective catalog digests a restart's consumed tool evidence names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CatalogChange<'a> {
    pub old: &'a str,
    pub new: &'a str,
}

/// A record that may be resumed in place, under its own SDK session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Resume {
    /// The frame protocol the record was written under, when it is not the current one. It
    /// says nothing about the copy; the next save records the current one.
    pub earlier_protocol: Option<u32>,
    /// The tool catalog differs from the saved one and the boundary proves why: the session
    /// resumes with the current catalog and prompt rather than the ones its copy saved.
    pub catalog_changed: bool,
    /// The session starts with the current system prompt and tool catalog instead of the saved
    /// ones: this resume carries a changed catalog, or an earlier one did (the copy may still
    /// hold the catalog it was resumed away from).
    pub current_system: bool,
    /// The model, instructions, output limit or reasoning effort differ from the saved ones and
    /// the boundary's member switch explains it: the session resumes as the new member.
    pub member_changed: bool,
}

impl Binding {
    /// Judges the record against the request, the host history and the transcript copy.
    ///
    /// Everything is looked at before anything is decided, so that a case is classified by
    /// *all* it found: one candidate reason alone (a missing copy, another writer's version,
    /// a completed batch the session never received) is a [`Cause::Candidate`]; anything else
    /// that differs with it, or any two things, is a [`Cause::Composite`] and no candidate.
    /// The transcript is read only when nothing else already says no.
    ///
    /// # Errors
    ///
    /// The [`Refusal`] for a record that cannot be resumed in place.
    pub(super) fn judge(
        &self,
        now: &Current<'_>,
        evidence: &Evidence<'_>,
        transcript: impl FnOnce() -> Transcript,
    ) -> Result<Resume, Refusal> {
        self.check_ownership(now.run_id, now.own_pid, now.holder_alive)?;
        if let Some(awaiting) = self.awaiting.as_ref()
            && !(awaiting.sent && self.has_first_response(evidence.conversation))
        {
            return Err(if awaiting.sent {
                self.first_request_unknown(awaiting)
            } else {
                self.awaiting_first_request(awaiting)
            });
        }
        // A turn that may have reached the model is never resumed or summarized from this record:
        // it is refused before anything else is looked at, and the transcript is not read.
        if let Some(in_flight) = self.in_flight.as_ref() {
            return Err(self.request_unknown(in_flight));
        }
        if self.session_id.trim().is_empty() {
            return Err(refuse(
                Cause::SessionUnrecorded,
                format!("The session record of {} names no session.", self.run_id),
                RECOVER_NEW_RUN,
            ));
        }
        // The copy is looked for under the session that took the run over, which is the session
        // the record names: another name is a copy nobody confirmed.
        if self
            .home
            .as_deref()
            .is_some_and(|home| home != self.session_id)
        {
            return Err(refuse(
                Cause::SessionUnrecorded,
                format!(
                    "The session record of {} names a copy that is not its session's.",
                    self.run_id
                ),
                RECOVER_NEW_RUN,
            ));
        }
        let contents: Vec<String> = evidence
            .conversation
            .iter()
            .map(|message| super::convert::content_digest(message))
            .collect();
        let mut found = self.differences(now);
        // A member switch is what explains the member's own settings. Anything else that
        // differs stays part of the refusal, and the copy below is still held to the position.
        let member_changed =
            evidence.member_switch && found.iter().any(|r| r.cause == Cause::SettingsChanged);
        if member_changed {
            found.retain(|r| r.cause != Cause::SettingsChanged);
        }
        let host = self.check_host(&contents);
        if !self.pending.is_empty() {
            found.push(if host.is_ok() {
                self.open_batch(evidence)
            } else {
                self.outcome_unknown()
            });
        }
        match host {
            Err(refusal) => found.push(refusal),
            Ok(()) if self.pending.is_empty() => {
                match &self.sdk {
                    None => found.push(self.no_sdk_position()),
                    Some(confirmed) => {
                        if confirmed.fingerprint.trim().is_empty()
                            || confirmed.opaque.trim().is_empty()
                        {
                            found.push(self.incomplete_sdk_position());
                        } else if found.iter().all(|r| r.cause.is_copy_neutral())
                            && let Err(refusal) = self.check_transcript(confirmed, &transcript())
                        {
                            found.push(refusal);
                        }
                    }
                }
                found.extend(self.untrusted_tail(evidence));
            }
            Ok(()) => {}
        }
        // A differing catalog that is the only difference, and that the boundary explains, is
        // carried by the resume itself. With anything else wrong, without the evidence, or on a
        // member switch (which changes the instructions and the model, never the tools), it
        // stays part of the refusal.
        let catalog_changed = !member_changed
            && evidence.catalog_change.is_some_and(|change| {
                self.catalog_digest == change.old && now.catalog_digest == change.new
            })
            && !found.is_empty()
            && found.iter().all(|r| r.cause == Cause::CatalogChanged);
        if catalog_changed {
            found.clear();
        }
        conclude(found).map(|()| Resume {
            earlier_protocol: (self.versions.protocol != now.versions.protocol)
                .then_some(self.versions.protocol),
            catalog_changed,
            current_system: catalog_changed
                || member_changed
                || self
                    .transition
                    .as_ref()
                    .is_some_and(|t| t.method.holds_current_system()),
            member_changed,
        })
    }

    /// Whose record this is, and whether another core still owns it. Nothing else can be
    /// trusted when this fails, so it ends the judgement at once.
    pub(super) fn check_ownership(
        &self,
        run_id: &str,
        own_pid: u32,
        holder_alive: &(dyn Fn(u32) -> bool + Sync),
    ) -> Result<(), Refusal> {
        let run = &self.run_id;
        if self.format != BINDING_FORMAT {
            return Err(refuse(
                Cause::OtherFormat,
                format!(
                    "The session record of {} has format {}, this build reads {BINDING_FORMAT}.",
                    run_id, self.format
                ),
                RECOVER_VERSION,
            ));
        }
        if run != run_id {
            return Err(refuse(
                Cause::OtherRun,
                format!("The session record belongs to {run}, not to {}.", run_id),
                RECOVER_NEW_RUN,
            ));
        }
        if self.holder != 0 && self.holder != own_pid && holder_alive(self.holder) {
            return Err(refuse(
                Cause::ForeignHolder,
                format!(
                    "The session of {run} is owned by the running core process {}.",
                    self.holder
                ),
                RECOVER_OWNER,
            ));
        }
        Ok(())
    }

    /// Every way the record differs from the request, in the order they are reported.
    fn differences(&self, now: &Current<'_>) -> Vec<Refusal> {
        let run = &self.run_id;
        let mut found = Vec::new();
        if self.profile != now.profile {
            found.push(refuse(
                Cause::ProfileChanged,
                format!(
                    "The session of {run} was written under profile {:?}, this request uses {:?}.",
                    self.profile, now.profile
                ),
                RECOVER_VERSION,
            ));
        }
        if self.account != now.account {
            found.push(refuse(
                Cause::AccountChanged,
                format!(
                    "The session of {run} belongs to account {:?}, the profile now runs as {:?}; a session is never handed to another account.",
                    self.account, now.account
                ),
                RECOVER_VERSION,
            ));
        }
        if self.versions.unrecorded() {
            found.push(refuse(
                Cause::VersionUnrecorded,
                format!(
                    "The session record of {run} names no SDK, Claude Code or Node version, so it cannot be told which build wrote its transcript copy."
                ),
                RECOVER_VERSION,
            ));
        } else if !self.versions.same_transcript_writer(now.versions) {
            found.push(candidate(
                Reason::VersionDifference(self.versions.differs_from(now.versions)),
                format!(
                    "The session of {run} was written by {:?}, this build runs {:?}.",
                    self.versions, now.versions
                ),
                RECOVER_VERSION,
            ));
        }
        if self.catalog_digest != now.catalog_digest {
            found.push(refuse(
                Cause::CatalogChanged,
                format!(
                    "The tool catalog of {run} differs from the one its session was started with (this build ships other tool schemas). A resumed Claude Code keeps the catalog saved in its own transcript, so the model would be shown the old schemas while the host runs the new ones; the resume is refused before anything is sent."
                ),
                RECOVER_NEW_RUN,
            ));
        }
        let effort_differs = self.effort.as_deref() != now.effort;
        if self.model != now.model
            || self.system_digest != now.system_digest
            || self.max_output_tokens != now.max_output_tokens
            || effort_differs
        {
            let effort_only = effort_differs
                && self.model == now.model
                && self.system_digest == now.system_digest
                && self.max_output_tokens == now.max_output_tokens;
            let reason = if effort_only {
                super::efforts::resumed_effort_fixed(run, self.effort.as_deref(), now.effort)
            } else {
                format!(
                    "The model, instructions, output limit or reasoning effort of {run} differ from the session's."
                )
            };
            found.push(refuse(Cause::SettingsChanged, reason, RECOVER_NEW_RUN));
        }
        found
    }

    /// A record whose session awaits the boundary's first request: whose it is, and whether
    /// that request had started. A session that was not sent it holds no history and is started
    /// again (the caller's); one whose send had started has an unknown outcome and is refused.
    /// The target the next request has is the request's own: profile, account and settings may
    /// have changed since, and that is not a reason to refuse here.
    ///
    /// # Errors
    /// Another core owns the record, or the first request had started.
    pub(super) fn judge_awaiting(
        &self,
        run_id: &str,
        own_pid: u32,
        holder_alive: &(dyn Fn(u32) -> bool + Sync),
        conversation: &[&Message],
    ) -> Result<Option<super::intent::Awaiting>, Refusal> {
        let Some(awaiting) = self.awaiting.clone() else {
            return Ok(None);
        };
        self.check_ownership(run_id, own_pid, holder_alive)?;
        if awaiting.sent {
            if self.has_first_response(conversation) {
                // The host saved B but may have stopped before acknowledging that save.
                // The usual identity, host history and transcript checks still apply.
                return Ok(None);
            }
            return Err(self.first_request_unknown(&awaiting));
        }
        Ok(Some(awaiting))
    }

    pub(super) fn has_first_response(&self, conversation: &[&Message]) -> bool {
        // The binding written before sending B has no host messages. The answer
        // adds a nonempty prefix ending in an assistant message to that binding.
        let Some(prefix) = conversation.get(..self.host.messages) else {
            return false;
        };
        prefix
            .last()
            .is_some_and(|message| message.role == crate::Role::Assistant)
            && fingerprint(
                &prefix
                    .iter()
                    .map(|message| super::convert::content_digest(message))
                    .collect::<Vec<_>>(),
            ) == self.host.fingerprint
    }

    fn request_unknown(&self, in_flight: &InFlight) -> Refusal {
        refuse(
            Cause::RequestUnknown,
            format!(
                "{} stopped while its turn {} was being sent to the session, and nothing says whether the model received it.",
                self.run_id, in_flight.turn
            ),
            RECOVER_REQUEST,
        )
    }

    fn first_request_unknown(&self, awaiting: &super::intent::Awaiting) -> Refusal {
        refuse(
            Cause::FirstRequestUnknown,
            format!(
                "{} stopped after the first request of its summary boundary (checkpoint {}) had started; its answer is not confirmed in host history, so it is not sent again, to this session or to another.",
                self.run_id, awaiting.key.checkpoint
            ),
            RECOVER_FIRST_REQUEST,
        )
    }

    fn awaiting_first_request(&self, awaiting: &super::intent::Awaiting) -> Refusal {
        refuse(
            Cause::AwaitingFirstRequest,
            format!(
                "{} has a session that was started for its summary boundary (checkpoint {}) and holds no history; it is not resumed.",
                self.run_id, awaiting.key.checkpoint
            ),
            RECOVER_FIRST_REQUEST,
        )
    }

    fn outcome_unknown(&self) -> Refusal {
        refuse(
            Cause::OutcomeUnknown,
            format!(
                "{} stopped while {} tool call(s) of its last step were unanswered ({}); their results cannot be returned to a session that no longer holds those calls.",
                self.run_id,
                self.pending.len(),
                self.pending.join(", ")
            ),
            RECOVER_OUTCOME,
        )
    }

    fn batch_fault(&self, fault: BatchFault) -> Refusal {
        refuse(
            Cause::BatchMismatch(fault),
            format!(
                "Start a new run or thread to continue; nothing is dispatched again. The record's {} unanswered call(s) ({}) are not answered by the host as that batch: {}.",
                self.pending.len(),
                brief(&self.pending),
                fault.describe()
            ),
            "the record is left as it is.",
        )
    }

    /// Classifies a record that names unanswered calls, from what the host holds. The host
    /// history has already been matched against the record, so the batch's content (names,
    /// arguments) is the host's own record of it; what is checked here is that the record's
    /// calls *are* that batch, in order, and that the host's results answer exactly it.
    fn open_batch(&self, evidence: &Evidence<'_>) -> Refusal {
        use crate::{ContentBlock, Role};
        if self.sdk.is_some() {
            return self.batch_fault(BatchFault::SdkPositionWithPending);
        }
        let conversation = evidence.conversation;
        let batch: Vec<&str> = self
            .host
            .messages
            .checked_sub(1)
            .and_then(|last| conversation.get(last))
            .filter(|message| message.role == Role::Assistant)
            .map(|message| {
                message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        if batch.len() != self.pending.len() || batch.iter().zip(&self.pending).any(|(a, b)| a != b)
        {
            return self.batch_fault(BatchFault::NotLastBatch);
        }
        let tail = &conversation[self.host.messages.min(conversation.len())..];
        let mut answered: Vec<&str> = Vec::new();
        let mut closed = false;
        for message in tail {
            if message.role != Role::User {
                return self.batch_fault(BatchFault::NotUserInput);
            }
            for block in &message.content {
                match block {
                    ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        ..
                    } => {
                        if closed {
                            return self.batch_fault(BatchFault::ResultsNotAdjacent);
                        }
                        if content.is_empty() {
                            return self.batch_fault(BatchFault::ResultEmpty);
                        }
                        answered.push(tool_call_id);
                    }
                    ContentBlock::Text { .. } | ContentBlock::Image { .. } => closed = true,
                    _ => return self.batch_fault(BatchFault::NotUserInput),
                }
            }
        }
        if answered.iter().any(|id| !batch.contains(id)) {
            return self.batch_fault(BatchFault::ResultsForeign);
        }
        if (1..answered.len()).any(|at| answered[..at].contains(&answered[at])) {
            return self.batch_fault(BatchFault::ResultsDuplicated);
        }
        let sealed = evidence.seal.is_some_and(|calls| {
            !calls.is_empty() && calls.iter().all(|call| self.pending.contains(call))
        });
        let sealed_wait = |results_confirmed: bool| Refusal {
            cause: Cause::SealedWait { results_confirmed },
            ..self.outcome_unknown()
        };
        if answered.is_empty() {
            return if sealed {
                sealed_wait(false)
            } else {
                self.outcome_unknown()
            };
        }
        if answered.len() < batch.len() {
            return self.outcome_unknown();
        }
        if answered != batch {
            return self.batch_fault(BatchFault::ResultsReordered);
        }
        if sealed {
            return sealed_wait(true);
        }
        candidate(
            Reason::CompletedBatch,
            format!(
                "Start a new run or thread to continue; no result is lost and no tool runs again. The {} tool call(s) of its last step finished on the host; its SDK session cannot be resumed with them.",
                self.pending.len()
            ),
            RECOVER_COMPLETED,
        )
    }

    /// T4, second route: what the host added after the record must be plain new user input.
    /// Looked at with every other difference, so that a candidate reason cannot hide a tail the
    /// session did not produce.
    fn untrusted_tail(&self, evidence: &Evidence<'_>) -> Option<Refusal> {
        let held = self.host.messages;
        if evidence.conversation.len() <= held {
            return None;
        }
        let shapes: Vec<String> = evidence.conversation[..held]
            .iter()
            .map(|message| super::convert::shape(message))
            .collect();
        super::convert::plan(evidence.conversation, &shapes, &[])
            .err()
            .map(|error| stale_record(&self.run_id, &error.to_string()))
    }

    fn no_sdk_position(&self) -> Refusal {
        refuse(
            Cause::UnexplainedNoSdk,
            format!(
                "The record of {} holds no confirmed SDK position: it was saved at a step whose response the SDK's own transcript did not yet hold in full, so the copy cannot be vouched for.",
                self.run_id
            ),
            RECOVER_NEW_RUN,
        )
    }

    fn incomplete_sdk_position(&self) -> Refusal {
        refuse(
            Cause::SdkPositionUnrecorded,
            format!(
                "The record of {} holds an incomplete confirmed SDK position.",
                self.run_id
            ),
            RECOVER_NEW_RUN,
        )
    }

    /// Checks the host's history against the position the session confirmed.
    fn check_host(&self, contents: &[String]) -> Result<(), Refusal> {
        let run = &self.run_id;
        if contents.len() < self.host.messages {
            return Err(refuse(
                Cause::HostBehindRecord,
                format!(
                    "The host history of {run} has {} messages but the session confirmed {}: the record is newer than the host (it was rolled back or the last step was never saved).",
                    contents.len(),
                    self.host.messages
                ),
                RECOVER_NEW_RUN,
            ));
        }
        if fingerprint(&contents[..self.host.messages]) != self.host.fingerprint {
            return Err(refuse(
                Cause::HostHistoryChanged,
                format!(
                    "The host history of {run} no longer matches the session's first {} messages (it was compacted, edited or answered by another model).",
                    self.host.messages
                ),
                RECOVER_NEW_RUN,
            ));
        }
        Ok(())
    }

    /// Checks the transcript copy against the position the host recorded for the SDK.
    fn check_transcript(
        &self,
        confirmed: &SdkPosition,
        transcript: &Transcript,
    ) -> Result<(), Refusal> {
        let run = &self.run_id;
        let found = match transcript {
            Transcript::Missing => {
                return Err(candidate(
                    Reason::CopyMissing,
                    format!("The SDK transcript copy of {run} is missing."),
                    RECOVER_NEW_RUN,
                ));
            }
            Transcript::Unreadable(why) => {
                return Err(refuse(
                    Cause::CopyUnreadable,
                    format!("The SDK transcript copy of {run} cannot be read: {why}."),
                    RECOVER_NEW_RUN,
                ));
            }
            Transcript::Found(found) => found,
        };
        if found != confirmed {
            return Err(refuse(
                mismatch(found, confirmed),
                format!(
                    "The SDK transcript copy of {run} (fingerprint {}, {} assistant messages ending at {:?}) is not the one the host confirmed (fingerprint {}, {} ending at {:?}): an entry is missing, altered or was added after the last confirmed step, so the copy and the host disagree about the conversation.",
                    short(&found.fingerprint),
                    found.assistant_messages,
                    found.last_assistant_id,
                    short(&confirmed.fingerprint),
                    confirmed.assistant_messages,
                    confirmed.last_assistant_id
                ),
                RECOVER_NEW_RUN,
            ));
        }
        Ok(())
    }
}

/// Where a copy that is not the confirmed one differs. A copy that is both shorter and longer
/// than the confirmed one (a lost tail and an appended one) was rewritten, not cut.
fn mismatch(found: &SdkPosition, confirmed: &SdkPosition) -> Cause {
    let same_last = found.last_assistant_id == confirmed.last_assistant_id;
    let shorter = found.assistant_messages < confirmed.assistant_messages
        || found.entries < confirmed.entries
        || (same_last && found.last_blocks < confirmed.last_blocks);
    let longer = found.assistant_messages > confirmed.assistant_messages
        || found.entries > confirmed.entries
        || (same_last && found.last_blocks > confirmed.last_blocks);
    match (shorter, longer) {
        (true, false) => Cause::TailMissing,
        (false, true) => Cause::TailAppended,
        (true, true) => Cause::ContentAltered,
        (false, false) if found.opaque != confirmed.opaque => Cause::OpaqueMismatch,
        (false, false) => Cause::ContentAltered,
    }
}

/// Decides from everything that was found. Exactly one candidate reason with at most a
/// catalog difference stays a candidate; no difference resumes; one other difference is that
/// refusal; anything more is a composite whose text is the first difference's.
fn conclude(mut found: Vec<Refusal>) -> Result<(), Refusal> {
    let catalog = found.iter().any(|r| r.cause == Cause::CatalogChanged);
    let others: Vec<&Refusal> = found
        .iter()
        .filter(|r| r.cause != Cause::CatalogChanged)
        .collect();
    if let [only] = others.as_slice()
        && only.cause.is_candidate()
    {
        let mut refusal = Refusal::clone(only);
        if let Cause::Candidate(candidate) = &mut refusal.cause {
            candidate.catalog_changed = catalog;
        }
        return Err(refusal);
    }
    match found.len() {
        0 => Ok(()),
        1 => Err(found.remove(0)),
        _ => {
            let first = found[0].clone();
            Err(Refusal {
                cause: Cause::Composite(found.into_iter().map(|r| r.cause).collect()),
                ..first
            })
        }
    }
}

/// At most one call ID, cut short, then a count: a refusal ends up in a terminal reason that
/// the runtime cuts at 500 characters, and a long list would push what to do out of it.
fn brief(calls: &[String]) -> String {
    let shown: Vec<String> = calls
        .iter()
        .take(1)
        .map(|id| id.chars().take(20).collect())
        .collect();
    match calls.len().saturating_sub(shown.len()) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

fn short(fingerprint: &str) -> &str {
    fingerprint.get(..12).unwrap_or(fingerprint)
}

/// Digest of the shapes the host confirmed, in order.
pub(super) fn fingerprint(shapes: &[String]) -> String {
    super::convert::digest(&shapes.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The refusal for a record that is older than the host's history: the host holds input the
/// session never saw, which cannot be replayed into it.
pub(super) fn stale_record(run_id: &str, detail: &str) -> Refusal {
    refuse(
        Cause::UntrustedTail,
        format!(
            "The session record of {run_id} is older than the host's conversation: the host went on without it ({detail})."
        ),
        RECOVER_NEW_RUN,
    )
}

/// The refusal for a run that has history but no record at all (T4, first route). There is no
/// ownership, host position or restart evidence to verify, so it is never a summary candidate.
pub(super) fn missing_record(run_id: &str) -> Refusal {
    refuse(
        Cause::NoRecord,
        format!(
            "Run {run_id} has history but no Claude Agent SDK session record: it did not start on the SDK backend (for example on the native backend, which this build no longer has), or its record is gone."
        ),
        RECOVER_NEW_RUN,
    )
}

/// How a run's directory is ended: see [`RunDir::reclaim`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// The run reached a terminal phase and may be continued under the same ID.
    Terminal,
    /// The run's thread was deleted: nothing of it stays.
    Deleted,
}

/// The persistent directory of one run: the transcript copy (`config/`) and the
/// binding. It outlives the core process and the live session; only the end of the run
/// (see [`RunDir::reclaim`]) or the deletion of its thread removes it.
#[derive(Debug, Clone)]
pub(super) struct RunDir(pub PathBuf);

impl RunDir {
    pub(super) fn config_dir(&self) -> PathBuf {
        self.0.join("config")
    }

    /// Where candidate sessions staged for a summary boundary live: inside the run's own
    /// directory, so that the end of the run or the deletion of its thread removes them
    /// together with the run, and apart from `config/` and the active binding, which a
    /// candidate never touches.
    pub(super) fn stage_root(&self) -> PathBuf {
        self.0.join("stage")
    }

    /// The private directory (its own `config/`) of the candidate session `session_id`.
    pub(super) fn candidate(&self, session_id: &str) -> Self {
        Self(self.stage_root().join(session_id))
    }

    /// The directory holding the transcript copy `binding` vouches for: this run directory, or
    /// the private directory of the session that took the run over at a summary boundary.
    pub(super) fn home_of(&self, binding: &Binding) -> Self {
        binding
            .home
            .as_deref()
            .map_or_else(|| self.clone(), |home| self.candidate(home))
    }

    #[cfg(test)]
    pub(super) fn exists(&self) -> bool {
        self.0.exists()
    }

    /// Whether the record's entry is there, without reading it or following it: a link that
    /// points nowhere is still the record's entry. A failure other than its absence is an
    /// error, never "no record".
    pub(super) fn has_record(&self) -> std::io::Result<bool> {
        match std::fs::symlink_metadata(self.0.join(BINDING_FILE)) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Reads the record. `Ok(None)` is "no record"; a record that cannot be read or
    /// parsed is a refusal for this run alone.
    pub(super) fn read(&self) -> Result<Option<Binding>, Refusal> {
        self.read_verified().1
    }

    /// [`Self::read`], and what the read saw of the file apart from whether it parses: the digest
    /// of the very bytes that were parsed (so a record that is judged is the one that is digested).
    pub(super) fn read_verified(&self) -> (Seen, Result<Option<Binding>, Refusal>) {
        let path = self.0.join(BINDING_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (Seen::Absent, Ok(None));
            }
            Err(error) => {
                return (
                    Seen::Unreadable,
                    Err(refuse(
                        Cause::RecordUnreadable,
                        format!(
                            "The session record {} cannot be read: {error}.",
                            path.display()
                        ),
                        RECOVER_NEW_RUN,
                    )),
                );
            }
        };
        let seen = Seen::Bytes(sha2::Sha256::digest(&bytes).into());
        let parsed = serde_json::from_slice(&bytes).map(Some).map_err(|error| {
            refuse(
                Cause::RecordUnparsable,
                format!(
                    "The session record {} cannot be parsed: {error}.",
                    path.display()
                ),
                RECOVER_NEW_RUN,
            )
        });
        (seen, parsed)
    }

    /// What the record's file is right now, without parsing it: absent, the digest of its bytes,
    /// or unreadable.
    pub(super) fn seen(&self) -> Seen {
        match std::fs::read(self.0.join(BINDING_FILE)) {
            Ok(bytes) => Seen::Bytes(sha2::Sha256::digest(&bytes).into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Seen::Absent,
            Err(_) => Seen::Unreadable,
        }
    }

    /// Replaces the record atomically: a reader sees the old record or the new one.
    pub(super) fn write(&self, binding: &Binding) -> std::io::Result<()> {
        let tmp = self.0.join(format!("{BINDING_FILE}.tmp"));
        let bytes = serde_json::to_vec_pretty(binding).map_err(std::io::Error::other)?;
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, self.0.join(BINDING_FILE))
    }

    /// Replaces the record atomically and durably: a reader sees the old record or the new one,
    /// and a crash that follows this write finds it on disk. For a record whose absence after a
    /// crash would make the next start unsafe (a first request about to be written).
    pub(super) fn write_durable(&self, binding: &Binding) -> std::io::Result<()> {
        use std::io::Write as _;
        let tmp = self.0.join(format!("{BINDING_FILE}.tmp"));
        let bytes = serde_json::to_vec_pretty(binding).map_err(std::io::Error::other)?;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, self.0.join(BINDING_FILE))?;
        std::fs::File::open(&self.0)?.sync_all()
    }

    /// Removes the record alone, keeping the copy. A missing record is already done.
    pub(super) fn remove_record(&self) -> std::io::Result<()> {
        match std::fs::remove_file(self.0.join(BINDING_FILE)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Ends a run's directory. A run that is deleted (its thread is gone) leaves nothing.
    ///
    /// A run that only ended (it can be continued under the same ID) never has a summary
    /// boundary classified here: whether a boundary is unfinished, was refused for certain or has
    /// an unknown outcome is decided by the run's next request, from the records a restart finds.
    /// So the two records that decision reads, `binding.json` and `intent.json`, stay byte for
    /// byte when any of these holds: a boundary record exists, the session record says a session
    /// awaits its first request (started or not), or the session record cannot be read (nothing
    /// is removed then). A boundary session whose first answer the host confirmed awaits nothing
    /// and is as finished as any run. Everything else (the transcript copy and the scratch
    /// directories) goes with the processes; with none of those holding, the whole directory
    /// goes. The launch record (`launch.json`, a regular file; see [`super::stop`]) stays with the
    /// two records in that case, because the evidence of the run's last tree is what a later
    /// recovery needs, and it holds nothing secret.
    ///
    /// # Errors
    /// What could not be read or removed.
    pub(super) fn reclaim(&self, end: End) -> std::io::Result<()> {
        // A run directory that is itself a link is not the run's: only the link goes, whatever
        // it points at is never listed or touched.
        match std::fs::symlink_metadata(&self.0) {
            Ok(meta) if meta.file_type().is_symlink() => return std::fs::remove_file(&self.0),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        if end == End::Deleted {
            return self.remove();
        }
        let boundary_record = match std::fs::metadata(self.0.join(super::intent::INTENT_FILE)) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        let unfinished = match self.read() {
            Ok(Some(binding)) => binding.awaiting.is_some(),
            Ok(None) => false,
            Err(refusal) => return Err(std::io::Error::other(refusal.to_string())),
        };
        // With neither record the run has no boundary to settle, and only the launch record stays
        // (a finished run is continued in place on the evidence of its last tree's stop, and that
        // is all of it that is read): the binding and the boundary record are never there to keep.
        let boundaries = boundary_record || unfinished;
        let entries = match std::fs::read_dir(&self.0) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut launch_kept = false;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            // The launch record is kept as a regular file only: a directory or a link of that name
            // is not one (a link is removed, not followed).
            if name == super::stop::LAUNCH_FILE && entry.file_type()?.is_file() {
                launch_kept = true;
                continue;
            }
            if boundaries && (name == BINDING_FILE || name == super::intent::INTENT_FILE) {
                continue;
            }
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
        if boundaries || launch_kept {
            return Ok(());
        }
        // No launch record to keep either: the directory goes with the rest.
        self.remove()
    }

    /// Removes the copy and the record. A missing directory is already done.
    pub(super) fn remove(&self) -> std::io::Result<()> {
        match std::fs::remove_dir_all(&self.0) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

/// What reading the transcript copy of a session found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Transcript {
    Missing,
    /// The file exists but is not a transcript the host can vouch for.
    Unreadable(String),
    Found(SdkPosition),
}

/// Reads the transcript copy of `session_id` under `config_dir`. The CLI writes one JSON
/// object per line; every line must parse, since a truncated or damaged line means the
/// copy is not what the SDK wrote.
fn transcript_text(config_dir: &Path, session_id: &str) -> Result<String, Transcript> {
    transcript_file(config_dir, session_id).map(|(_, text)| text)
}

/// [`transcript_text`] with the path of the file it read.
fn transcript_file(config_dir: &Path, session_id: &str) -> Result<(PathBuf, String), Transcript> {
    let file = format!("{session_id}.jsonl");
    let projects = config_dir.join("projects");
    // Only a projects directory that is truly absent is a missing copy; a failure to look, or a
    // projects entry that is not a directory, says nothing about whether the copy exists. A stray
    // file among the project directories is skipped.
    let absent = |error: &std::io::Error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    };
    let entries = match std::fs::read_dir(&projects) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Transcript::Missing);
        }
        Err(error) => {
            return Err(Transcript::Unreadable(format!(
                "the projects directory cannot be listed ({error})"
            )));
        }
    };
    let mut failure: Option<String> = None;
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path().join(&file),
            Err(error) => {
                failure.get_or_insert(error.to_string());
                continue;
            }
        };
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                return std::fs::read_to_string(&path)
                    .map(|text| (path, text))
                    .map_err(|error| Transcript::Unreadable(error.to_string()));
            }
            Ok(_) => {
                failure.get_or_insert(format!("{} is not a file", path.display()));
            }
            Err(error) if absent(&error) => {}
            Err(error) => {
                failure.get_or_insert(error.to_string());
            }
        }
    }
    Err(failure.map_or(Transcript::Missing, Transcript::Unreadable))
}

pub(super) fn read_transcript(config_dir: &Path, session_id: &str) -> Transcript {
    match transcript_text(config_dir, session_id) {
        Ok(text) => position_of(&text).map_or_else(Transcript::Unreadable, Transcript::Found),
        Err(other) => other,
    }
}

/// The turn the host has not seen the end of: the position of the copy when it began, and the ID
/// of each assistant message the host has received in it since, oldest first. Only what the host
/// itself recorded; nothing is read back from the copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OpenTurn {
    pub base: SdkPosition,
    pub received: Vec<String>,
}

/// Why a copy is not one a summary may follow a refused request on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum RefusedCopyFault {
    #[error("the transcript copy is missing")]
    Missing,
    #[error("the transcript copy cannot be read: {0}")]
    Unreadable(String),
    #[error("line {line} of the transcript copy is not valid JSON ({category:?})")]
    NotJson {
        line: usize,
        category: serde_json::error::Category,
    },
    #[error("the copy holds fewer conversation entries than the position the host confirmed")]
    Shorter,
    #[error("the confirmed part of the copy is not the one the host recorded ({0:?})")]
    ConfirmedPartDiffers(Cause),
    #[error("line {line} of the copy after the confirmed position is damaged: {what}")]
    Malformed { line: usize, what: Damage },
    #[error("line {line} of the copy holds an assistant message the host did not receive")]
    UnreceivedAssistant { line: usize },
    #[error("line {line} of the copy is of the kind {kind}, which the host does not know")]
    UnknownLine { line: usize, kind: String },
}

/// What is wrong with an entry of the copy after the confirmed position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum Damage {
    #[error("no type")]
    NoType,
    #[error("no message object")]
    NoMessage,
    #[error("no role, or one other than its type")]
    Role,
    #[error("an assistant message without an ID, or one that is only blanks")]
    NoId,
    #[error("an assistant message without content")]
    NoContent,
    #[error(
        "a content block that is not one an assistant message of the host holds, or lacks a field of its kind"
    )]
    Block,
    #[error("a bookkeeping line that carries a message")]
    BookkeepingMessage,
    #[error("an API-error flag that is not a boolean")]
    ErrorFlag,
}

/// The position of a copy that holds nothing: what a session the host started from nothing has
/// until its first request is written.
pub(super) fn empty_position() -> SdkPosition {
    position_of("").unwrap_or_default()
}

/// Checks the copy of a session whose last request was refused for certain. The copy is
/// discarded afterwards and never resumed, and the summary that follows is made from the host's
/// record alone, so two things are checked and nothing else:
///
/// 1. the copy is readable and its first `base.entries` conversation entries are exactly the
///    position the host confirmed at the end of the last completed turn (the comparison a
///    resume makes);
/// 2. after that position it holds no assistant message the host did not receive (`received`:
///    the IDs of the assistant messages of the open turn), apart from the CLI's own record of
///    an API error (an assistant entry flagged `isApiErrorMessage` that is also the synthetic
///    message the pinned CLI writes with the flag: `model` `<synthetic>`, text blocks only).
///
/// What is read: every line after the last confirmed entry, into the closed set of [`read_line`]
/// (user, assistant, the known bookkeeping kinds); a line outside it, a block outside the four
/// an assistant message holds, or a field of the wrong type is refused, never skipped. For an
/// assistant message that is the ID, the flag, `model` and the block kinds and their required
/// fields, and nothing of what the blocks say.
///
/// What is not read: the content of a user entry (what the host sent: text, images, results,
/// queued input), the text, signature and `is_error` of anything, and the confirmed part beyond
/// the resume comparison. The record of an API error is known by its shape alone, so a copy
/// altered to wear that shape is accepted; the same is true of an assistant message whose ID the
/// host did receive but whose blocks are not those it received.
pub(super) fn check_refused_copy(
    config_dir: &Path,
    session_id: &str,
    base: &SdkPosition,
    received: &[String],
) -> Result<(), RefusedCopyFault> {
    let text = match transcript_text(config_dir, session_id) {
        Ok(text) => text,
        Err(Transcript::Missing) => return Err(RefusedCopyFault::Missing),
        Err(Transcript::Unreadable(why)) => return Err(RefusedCopyFault::Unreadable(why)),
        Err(Transcript::Found(_)) => {
            return Err(RefusedCopyFault::Unreadable(
                "a copy was found where none was reported".to_owned(),
            ));
        }
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut parsed: Vec<(usize, serde_json::Value)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let entry: serde_json::Value =
            serde_json::from_str(line).map_err(|error| RefusedCopyFault::NotJson {
                line: index + 1,
                category: error.classify(),
            })?;
        parsed.push((index, entry));
    }
    let is_conversation =
        |entry: &serde_json::Value| matches!(entry["type"].as_str(), Some("user" | "assistant"));
    let confirmed = usize::try_from(base.entries).unwrap_or(usize::MAX);
    let conversation = parsed
        .iter()
        .filter(|(_, entry)| is_conversation(entry))
        .count();
    if conversation < confirmed {
        return Err(RefusedCopyFault::Shorter);
    }
    let cut = parsed
        .iter()
        .filter(|(_, entry)| is_conversation(entry))
        .nth(confirmed)
        .map_or(lines.len(), |(index, _)| *index);
    let prefix = position_of(&lines[..cut].join("\n")).map_err(RefusedCopyFault::Unreadable)?;
    if &prefix != base {
        return Err(RefusedCopyFault::ConfirmedPartDiffers(mismatch(
            &prefix, base,
        )));
    }
    // The lines after the last confirmed entry, bookkeeping and conversation alike.
    let tail_start = confirmed
        .checked_sub(1)
        .and_then(|last| {
            parsed
                .iter()
                .filter(|(_, entry)| is_conversation(entry))
                .nth(last)
        })
        .map_or(0, |(index, _)| index + 1);
    for (index, entry) in parsed.iter().filter(|(index, _)| *index >= tail_start) {
        let line = index + 1;
        match read_line(entry) {
            Ok(Line::Bookkeeping | Line::User) => {}
            Ok(Line::Assistant { id, api_error }) => {
                if !api_error && !received.iter().any(|held| held == id) {
                    return Err(RefusedCopyFault::UnreceivedAssistant { line });
                }
            }
            Err(LineFault::Damaged(what)) => {
                return Err(RefusedCopyFault::Malformed { line, what });
            }
            Err(LineFault::UnknownKind(kind)) => {
                return Err(RefusedCopyFault::UnknownLine { line, kind });
            }
        }
    }
    Ok(())
}

/// The `type`s of the lines the pinned CLI (2.1.355) writes besides the conversation, as seen in
/// the copies of the offline runs (`api-request-route` and `call-started` were added for this
/// pin): none of them carries a `message` of its own, except `api-request-blob`, which carries
/// the request body it recorded. `call-started` records the start of a tool call (the tool's
/// name and input, the ids of the call and of the prompt). Any other kind is not one the host
/// knows how to read, and is refused (a different CLI may write more: the pin is checked by a
/// test, so that an update asks for this list to be looked at again).
const BOOKKEEPING: [&str; 10] = [
    "queue-operation",
    "atis-latch",
    "last-prompt",
    "tools-used",
    "attachment",
    "api-request",
    "api-request-shape",
    "api-request-blob",
    "api-request-route",
    "call-started",
];

/// What a line of the copy after the confirmed position is, as far as the check needs.
enum Line<'a> {
    Bookkeeping,
    /// A user entry. Its content (text, images, results, queued input) is not read.
    User,
    /// An assistant entry: its message ID, and whether it is the CLI's own record of an API error.
    Assistant {
        id: &'a str,
        api_error: bool,
    },
}

/// Why a line is not one of the [`Line`]s.
enum LineFault {
    Damaged(Damage),
    /// A `type` the host does not know, shown only if it is short and plain.
    UnknownKind(String),
}

/// The block kinds an assistant message of the host holds (`convert::step_from_completed`), each
/// with the fields `convert::block_key` reads. Nothing else is an assistant block.
enum Block {
    Text(String),
    Thinking,
    RedactedThinking,
    ToolUse,
}

fn read_block(block: &serde_json::Value) -> Result<Block, Damage> {
    let text_of = |field: &str| block[field].as_str();
    let named = |field: &str| text_of(field).filter(|value| !value.trim().is_empty());
    match block["type"].as_str() {
        Some("text") => text_of("text")
            .map(|text| Block::Text(text.to_owned()))
            .ok_or(Damage::Block),
        Some("thinking") => text_of("thinking")
            .map(|_| Block::Thinking)
            .ok_or(Damage::Block),
        Some("redacted_thinking") => named("data")
            .map(|_| Block::RedactedThinking)
            .ok_or(Damage::Block),
        Some("tool_use") => {
            (named("id").is_some() && named("name").is_some() && block["input"].is_object())
                .then_some(Block::ToolUse)
                .ok_or(Damage::Block)
        }
        _ => Err(Damage::Block),
    }
}

/// A `type` for the reason a line is refused: short, letters, digits, `-` and `_` only.
fn shown_kind(kind: &str) -> String {
    let plain = !kind.is_empty()
        && kind.len() <= 40
        && kind
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if plain { kind } else { "(not shown)" }.to_owned()
}

/// Reads one line of the tail into the closed set of [`Line`]s; anything outside it is an error,
/// never skipped:
///
/// - a line is an object whose `type` is text;
/// - `user`: `message` is an object whose `role` is `user`;
/// - `assistant`: `message` is an object whose `role` is `assistant`, whose `id` is not blank
///   and whose `content` is a non-empty array of [`Block`]s, and `isApiErrorMessage` is absent or
///   a boolean; it is the CLI's record of an API error only if the flag is true, `model` is
///   `<synthetic>` and every block is a text that is not blank;
/// - one of the [`BOOKKEEPING`] kinds: no `message` at the top level, except `api-request-blob`,
///   whose `message`, if there is one, is an object with the role `user`, `assistant` or
///   `system` (the entry the CLI adds to `messages` for the 5.x models; a blob is the CLI's
///   record of what it sent, never conversation, and a `user` or `assistant` line still needs
///   its own role);
/// - any other `type`: refused with its name.
fn read_line(entry: &serde_json::Value) -> Result<Line<'_>, LineFault> {
    let damaged = |what| Err(LineFault::Damaged(what));
    if !entry.is_object() {
        return damaged(Damage::NoType);
    }
    let Some(kind) = entry["type"].as_str() else {
        return damaged(Damage::NoType);
    };
    let message = entry.get("message");
    let object = || {
        message
            .filter(|message| message.is_object())
            .ok_or(LineFault::Damaged(Damage::NoMessage))
    };
    match kind {
        "user" => {
            let message = object()?;
            if message["role"] != "user" {
                return damaged(Damage::Role);
            }
            Ok(Line::User)
        }
        "assistant" => {
            let message = object()?;
            if message["role"] != "assistant" {
                return damaged(Damage::Role);
            }
            let Some(id) = message["id"].as_str().filter(|id| !id.trim().is_empty()) else {
                return damaged(Damage::NoId);
            };
            let Some(content) = message["content"]
                .as_array()
                .filter(|content| !content.is_empty())
            else {
                return damaged(Damage::NoContent);
            };
            let blocks = content
                .iter()
                .map(read_block)
                .collect::<Result<Vec<_>, _>>()
                .map_err(LineFault::Damaged)?;
            let flagged = match entry.get("isApiErrorMessage") {
                None => false,
                Some(serde_json::Value::Bool(flag)) => *flag,
                Some(_) => return damaged(Damage::ErrorFlag),
            };
            let api_error = flagged
                && message["model"] == "<synthetic>"
                && blocks
                    .iter()
                    .all(|block| matches!(block, Block::Text(text) if !text.trim().is_empty()));
            Ok(Line::Assistant { id, api_error })
        }
        "api-request-blob" => {
            if message.is_some()
                && !matches!(
                    object()?["role"].as_str(),
                    Some("user" | "assistant" | "system")
                )
            {
                return damaged(Damage::Role);
            }
            Ok(Line::Bookkeeping)
        }
        known if BOOKKEEPING.contains(&known) => {
            if message.is_some() {
                return damaged(Damage::BookkeepingMessage);
            }
            Ok(Line::Bookkeeping)
        }
        unknown => Err(LineFault::UnknownKind(shown_kind(unknown))),
    }
}

/// The position of the transcript copy, if it holds the whole of the assistant message
/// `message_id` (the response the host just confirmed) as its last one. One assistant message
/// is written as several lines, one per content block, so the ID of the last line alone does
/// not say the message is complete: its blocks must be the ones the SDK reported.
#[cfg(test)]
pub(super) fn confirmed_position(
    config_dir: &Path,
    session_id: &str,
    message_id: &str,
    blocks: &[String],
) -> Result<SdkPosition, String> {
    confirmed_copy(config_dir, session_id, message_id, blocks).map(|(position, _)| position)
}

/// Where the confirmed bytes of a transcript copy are: the file (relative to the config
/// directory) and how many of its leading bytes the position was read from. The file only grows,
/// so these bytes stay what was confirmed while the run goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CopyExtent {
    pub rel: PathBuf,
    pub bytes: u64,
}

/// [`confirmed_position`] with the extent of the bytes it was read from.
pub(super) fn confirmed_copy(
    config_dir: &Path,
    session_id: &str,
    message_id: &str,
    blocks: &[String],
) -> Result<(SdkPosition, CopyExtent), String> {
    // One read: the fingerprint and the blocks are of the same bytes.
    let (path, text) = transcript_file(config_dir, session_id)
        .map_err(|_| "the transcript copy is missing or unreadable".to_owned())?;
    let rel = path
        .strip_prefix(config_dir)
        .map_err(|_| "the transcript copy is outside its directory".to_owned())?
        .to_owned();
    let found = position_of(&text)?;
    if found.last_assistant_id.as_deref() != Some(message_id) {
        return Err(format!(
            "the copy ends at {:?}, the confirmed response is {message_id}",
            found.last_assistant_id
        ));
    }
    let held = blocks_in(&text, message_id);
    if held != blocks {
        return Err(format!(
            "the copy holds {} of the {} blocks of {message_id}",
            held.len(),
            blocks.len()
        ));
    }
    Ok((
        found,
        CopyExtent {
            rel,
            bytes: text.len() as u64,
        },
    ))
}

/// The content blocks of assistant message `message_id`, in file order, as the keys
/// `convert::block_key` gives them.
fn blocks_in(transcript: &str, message_id: &str) -> Vec<String> {
    transcript
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| entry["type"] == "assistant" && entry["message"]["id"] == message_id)
        .flat_map(|entry| {
            entry["message"]["content"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|block| super::convert::block_key(&block))
        .collect()
}

/// The conversation of a transcript: its user and assistant entries, each by identity
/// (`uuid`, API message ID) and full content, in file order. Bookkeeping entries
/// (queue operations, attachments, request shapes) are not part of the conversation.
fn position_of(transcript: &str) -> Result<SdkPosition, String> {
    let mut ids: Vec<String> = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    let mut opaque: Vec<String> = Vec::new();
    for (index, line) in transcript.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let entry: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("line {} is not valid JSON ({error})", index + 1))?;
        let kind = entry["type"].as_str().unwrap_or_default();
        if kind != "assistant" && kind != "user" {
            continue;
        }
        let message = &entry["message"];
        if message.is_null() {
            return Err(format!(
                "line {} is a {kind} entry without a message",
                index + 1
            ));
        }
        if kind == "assistant" {
            let id = message["id"]
                .as_str()
                .ok_or_else(|| format!("line {} is an assistant entry without an ID", index + 1))?;
            if !ids.iter().any(|seen| seen == id) {
                ids.push(id.to_owned());
            }
            for block in message["content"].as_array().into_iter().flatten() {
                if matches!(
                    block["type"].as_str(),
                    Some("thinking" | "redacted_thinking")
                ) && let Some(key) = super::convert::block_key(block)
                {
                    let signature = block["signature"].as_str().unwrap_or_default();
                    opaque.push(format!("{key}|{signature}"));
                }
            }
        }
        let identity = serde_json::json!({
            "type": kind,
            "uuid": entry["uuid"],
            "id": message["id"],
            "role": message["role"],
            "content": message["content"],
        });
        entries.push(super::convert::canonical(&identity));
    }
    let last_assistant_id = ids.pop();
    let last_blocks = last_assistant_id
        .as_deref()
        .map_or(0, |id| blocks_in(transcript, id).len() as u64);
    Ok(SdkPosition {
        assistant_messages: ids.len() as u64 + u64::from(last_assistant_id.is_some()),
        last_assistant_id,
        fingerprint: super::convert::digest(
            &entries.iter().map(String::as_str).collect::<Vec<_>>(),
        ),
        entries: entries.len() as u64,
        last_blocks,
        opaque: super::convert::digest(&opaque.iter().map(String::as_str).collect::<Vec<_>>()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdk_boundary::{Finding, VersionField};
    use crate::{ContentBlock, Role, ToolResultContent};

    fn versions() -> Versions {
        Versions {
            protocol: PROTOCOL_VERSION,
            sdk: "1".into(),
            claude_code: "2".into(),
            node: "3".into(),
        }
    }

    fn confirmed() -> SdkPosition {
        SdkPosition {
            assistant_messages: 2,
            last_assistant_id: Some("msg_2".into()),
            fingerprint: "transcript-fp".into(),
            entries: 4,
            last_blocks: 1,
            opaque: "opaque-fp".into(),
        }
    }

    // Given: a run directory with no record, a record, a record that does not parse, one that
    //        cannot be read (a directory in its place), and one rewritten with other bytes
    // When: the record is read with its digest
    // Then: the digest is of the very bytes that were parsed, whether or not they parse; absence
    //       and an unreadable file are told apart from bytes; `read` is the same read as before
    #[test]
    fn read_verified_digests_the_bytes_it_parsed() {
        use sha2::Digest as _;
        let temp = tempfile::tempdir().unwrap();
        let dir = RunDir(temp.path().to_path_buf());
        let (seen, record) = dir.read_verified();
        assert_eq!(seen, Seen::Absent);
        assert!(matches!(record, Ok(None)));
        assert_eq!(dir.seen(), Seen::Absent);

        dir.write(&settled()).unwrap();
        let bytes = std::fs::read(dir.0.join(BINDING_FILE)).unwrap();
        let digest: [u8; 32] = sha2::Sha256::digest(&bytes).into();
        let (seen, record) = dir.read_verified();
        assert_eq!(seen, Seen::Bytes(digest));
        assert_eq!(record.unwrap(), Some(settled()));
        assert_eq!(
            dir.seen(),
            Seen::Bytes(digest),
            "the same bytes, the same digest"
        );
        assert_eq!(dir.read().unwrap(), Some(settled()));

        let mut other = settled();
        other.model = "another".into();
        dir.write(&other).unwrap();
        assert_ne!(dir.seen(), Seen::Bytes(digest), "other bytes, other digest");

        std::fs::write(dir.0.join(BINDING_FILE), b"{ not a record").unwrap();
        let (seen, record) = dir.read_verified();
        assert_eq!(
            seen,
            Seen::Bytes(sha2::Sha256::digest(b"{ not a record").into()),
            "bytes that do not parse still have a digest"
        );
        assert!(record.is_err());

        std::fs::remove_file(dir.0.join(BINDING_FILE)).unwrap();
        std::fs::create_dir(dir.0.join(BINDING_FILE)).unwrap();
        let (seen, record) = dir.read_verified();
        assert_eq!(seen, Seen::Unreadable);
        assert!(record.is_err());
        assert_eq!(dir.seen(), Seen::Unreadable);
    }

    fn text(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    fn call(id: &str, path: &str) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: "read".into(),
            input: serde_json::json!({ "path": path }),
        }
    }

    fn result(id: &str) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_call_id: id.into(),
            content: vec![ToolResultContent::Text {
                text: format!("content of {id}"),
            }],
            is_error: false,
        }
    }

    fn user(blocks: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::User,
            content: blocks,
        }
    }

    /// The host history the fixtures share: a settled turn (0, 1), a request whose step
    /// called two tools (2, 3), and the user messages answering them, one per call, as the runtime
    /// records them (4, 5).
    fn history() -> Vec<Message> {
        vec![
            text(Role::User, "hi"),
            text(Role::Assistant, "hello"),
            text(Role::User, "run it"),
            Message {
                role: Role::Assistant,
                content: vec![call("call-1", "a"), call("call-2", "b")],
            },
            user(vec![result("call-1")]),
            user(vec![result("call-2")]),
        ]
    }

    /// The same answers in one message.
    fn history_in_one_message() -> Vec<Message> {
        let mut messages = history();
        messages.pop();
        messages[4] = user(vec![result("call-1"), result("call-2")]);
        messages
    }

    fn fingerprint_of(messages: &[Message]) -> String {
        fingerprint(
            &messages
                .iter()
                .map(super::super::convert::content_digest)
                .collect::<Vec<_>>(),
        )
    }

    /// A record saved at the end of a settled turn: two host messages, a confirmed SDK position.
    fn settled() -> Binding {
        Binding {
            format: BINDING_FORMAT,
            run_id: "run-1".into(),
            profile: "sdk".into(),
            account: "acct-a".into(),
            session_id: "s".into(),
            versions: versions(),
            model: "m".into(),
            system_digest: "sys".into(),
            catalog_digest: "cat".into(),
            max_output_tokens: Some(64),
            effort: None,
            host: HostPosition {
                messages: 2,
                fingerprint: fingerprint_of(&history()[..2]),
            },
            sdk: Some(confirmed()),
            pending: Vec::new(),
            turns: 1,
            holder: 0,
            transition: None,
            home: None,
            awaiting: None,
            in_flight: None,
            catalog_evidence: None,
        }
    }

    /// A record saved at the step that called two tools: the batch is open, no SDK position.
    fn open() -> Binding {
        Binding {
            host: HostPosition {
                messages: 4,
                fingerprint: fingerprint_of(&history()[..4]),
            },
            sdk: None,
            pending: vec!["call-1".into(), "call-2".into()],
            ..settled()
        }
    }

    fn now<'a>(versions: &'a Versions, alive: &'a (dyn Fn(u32) -> bool + Sync)) -> Current<'a> {
        Current {
            run_id: "run-1",
            profile: "sdk",
            account: "acct-a",
            versions,
            model: "m",
            system_digest: "sys",
            catalog_digest: "cat",
            max_output_tokens: Some(64),
            effort: None,
            own_pid: 10,
            holder_alive: alive,
        }
    }

    fn judged(
        binding: &Binding,
        now: &Current<'_>,
        conversation: &[Message],
        seal: Option<&[String]>,
        transcript: Transcript,
    ) -> Result<Resume, Refusal> {
        let refs: Vec<&Message> = conversation.iter().collect();
        binding.judge(
            now,
            &Evidence {
                conversation: &refs,
                seal,
                catalog_change: None,
                member_switch: false,
            },
            || transcript,
        )
    }

    /// Judges with the current build, a dead holder and the matching copy.
    fn judge_plain(binding: &Binding, conversation: &[Message]) -> Result<Resume, Refusal> {
        let v = versions();
        let alive = |_: u32| false;
        let transcript = binding
            .sdk
            .clone()
            .map_or(Transcript::Missing, Transcript::Found);
        judged(binding, &now(&v, &alive), conversation, None, transcript)
    }

    fn cause(result: Result<Resume, Refusal>) -> Cause {
        let refusal = result.expect_err("refused");
        assert!(
            !refusal.recovery.is_empty() && !refusal.reason.is_empty(),
            "every refusal names its reason and a way out"
        );
        refusal.cause
    }

    fn candidate_of(reason: Reason) -> Cause {
        Cause::Candidate(Candidate {
            reason,
            catalog_changed: false,
        })
    }

    // Given: a record saved under another catalog digest, judged with and without the boundary
    // proving the catalog change
    // When: each is judged, with the transcript copy matching, missing or holding another tail
    // Then: proven and alone, it resumes carrying the catalog (and says so); unproven it is
    // refused as before; proven beside any other difference it stays part of that refusal; a
    // matching catalog needs no carrying even with the proof
    #[test]
    fn a_proven_catalog_change_alone_is_carried_by_the_resume() {
        let alive = |_: u32| false;
        let v = versions();
        let conversation = history()[..2].to_vec();
        let mut changed = settled();
        changed.catalog_digest = "other".into();
        let proof = Some(("other", "cat"));
        let run =
            |b: &Binding, change: Option<(&str, &str)>, v: &Versions, transcript: Transcript| {
                let refs: Vec<&Message> = conversation.iter().collect();
                b.judge(
                    &now(v, &alive),
                    &Evidence {
                        conversation: &refs,
                        seal: None,
                        catalog_change: change.map(|(old, new)| CatalogChange { old, new }),
                        member_switch: false,
                    },
                    || transcript,
                )
            };
        assert_eq!(
            run(&changed, proof, &v, Transcript::Found(confirmed())),
            Ok(Resume {
                earlier_protocol: None,
                catalog_changed: true,
                current_system: true,
                member_changed: false
            })
        );
        assert_eq!(
            run(&changed, None, &v, Transcript::Found(confirmed()))
                .unwrap_err()
                .cause,
            Cause::CatalogChanged
        );
        // The copy is still held to the confirmed position: the proof explains the catalog only.
        let mut altered = confirmed();
        altered.fingerprint = "other-fp".into();
        assert_eq!(
            run(&changed, proof, &v, Transcript::Found(altered))
                .unwrap_err()
                .cause,
            Cause::Composite(vec![Cause::CatalogChanged, Cause::ContentAltered])
        );
        let missing = run(&changed, proof, &v, Transcript::Missing).unwrap_err();
        assert_eq!(
            missing.cause,
            Cause::Candidate(Candidate {
                reason: Reason::CopyMissing,
                catalog_changed: true,
            })
        );
        let other_writer = Versions {
            claude_code: "9".into(),
            ..versions()
        };
        assert!(matches!(
            run(
                &changed,
                proof,
                &other_writer,
                Transcript::Found(confirmed())
            )
            .unwrap_err()
            .cause,
            Cause::Candidate(Candidate {
                reason: Reason::VersionDifference(_),
                catalog_changed: true,
            })
        ));
        let mut other_account = changed.clone();
        other_account.account = "acct-b".into();
        assert_eq!(
            run(&other_account, proof, &v, Transcript::Found(confirmed()))
                .unwrap_err()
                .cause,
            Cause::Composite(vec![Cause::AccountChanged, Cause::CatalogChanged])
        );
        let mut other_model = changed.clone();
        other_model.model = "n".into();
        assert!(matches!(
            run(&other_model, proof, &v, Transcript::Found(confirmed()))
                .unwrap_err()
                .cause,
            Cause::Composite(causes) if causes.contains(&Cause::SettingsChanged)
        ));
        // Evidence that is empty, or valid for another pair of catalogs (the record's or the
        // request's catalog is not the one it names, or the pair is the wrong way round), explains
        // nothing: the difference stays a refusal.
        for other in [
            Some(("", "cat")),
            Some(("other", "")),
            Some(("", "")),
            Some(("elsewhere", "cat")),
            Some(("other", "elsewhere")),
            Some(("cat", "other")),
        ] {
            assert_eq!(
                run(&changed, other, &v, Transcript::Found(confirmed()))
                    .unwrap_err()
                    .cause,
                Cause::CatalogChanged,
                "{other:?}"
            );
        }
        // Nothing to carry: the proof alone changes nothing.
        assert_eq!(
            run(&settled(), proof, &v, Transcript::Found(confirmed())),
            Ok(Resume {
                earlier_protocol: None,
                catalog_changed: false,
                current_system: false,
                member_changed: false
            })
        );
    }

    // Given: a record whose last transition resumed with the current catalog, and the same
    // record once the transition is gone
    // When: each is judged with an unchanged catalog
    // Then: the first keeps handing the CLI the current prompt and catalog (the copy may still
    // hold the old ones); the other resumes with the saved ones. The transition survives a save
    // and a record that predates the field still reads
    #[test]
    fn a_later_resume_keeps_the_current_catalog_after_a_carried_change() {
        let mut carried = settled();
        carried.transition = Some(Transition {
            boundary_id: "b-1".into(),
            method: Method::ResumeCurrentCatalog,
            reasons: vec!["planned".into()],
            old_build: Some("old".into()),
            new_build: Some("new".into()),
            old_catalog: Some("fp-old".into()),
            new_catalog: Some("fp-new".into()),
            old_catalog_digest: "before".into(),
            new_catalog_digest: "cat".into(),
            session_id: "s".into(),
            host_messages: 2,
            sdk_entries: Some(4),
            member: None,
            old_model: None,
            new_model: None,
            old_system_digest: None,
            new_system_digest: None,
            replaced: None,
            checkpoint: None,
            finding: None,
        });
        let resume = judge_plain(&carried, &history()[..2]).unwrap();
        assert!(!resume.catalog_changed && resume.current_system);
        let mut plain = carried.clone();
        plain.transition = None;
        assert!(!judge_plain(&plain, &history()[..2]).unwrap().current_system);
        let saved = serde_json::to_string(&carried).unwrap();
        assert_eq!(serde_json::from_str::<Binding>(&saved).unwrap(), carried);
        let mut old_record: serde_json::Value = serde_json::from_str(&saved).unwrap();
        old_record.as_object_mut().unwrap().remove("transition");
        assert_eq!(
            serde_json::from_value::<Binding>(old_record).unwrap(),
            plain
        );
        assert!(
            !serde_json::to_string(&plain)
                .unwrap()
                .contains("transition")
        );
    }

    // Given: a record saved at the end of a settled turn and the host history it agreed on
    // When: it is judged with the host ahead by this request's input
    // Then: it resumes under its own session, naming no earlier protocol
    #[test]
    fn a_matching_record_resumes() {
        let mut conversation = history()[..2].to_vec();
        assert_eq!(
            judge_plain(&settled(), &conversation),
            Ok(Resume {
                earlier_protocol: None,
                catalog_changed: false,
                current_system: false,
                member_changed: false
            })
        );
        conversation.push(text(Role::User, "more"));
        assert!(judge_plain(&settled(), &conversation).is_ok());
    }

    // Given: a record written under another frame protocol, and the same record with one
    // more thing wrong
    // When: each is judged
    // Then: the protocol alone resumes the same session and names the earlier protocol; it
    // excuses nothing else
    #[test]
    fn a_record_of_another_frame_protocol_alone_resumes_the_same_session() {
        let mut b = settled();
        b.versions.protocol = PROTOCOL_VERSION - 1;
        assert_eq!(
            judge_plain(&b, &history()[..2]),
            Ok(Resume {
                earlier_protocol: Some(PROTOCOL_VERSION - 1),
                catalog_changed: false,
                current_system: false,
                member_changed: false
            })
        );
        b.account = "acct-b".into();
        assert_eq!(
            cause(judge_plain(&b, &history()[..2])),
            Cause::AccountChanged
        );
        let mut open = open();
        open.versions.protocol = PROTOCOL_VERSION - 1;
        assert_eq!(
            cause(judge_plain(&open, &history())),
            candidate_of(Reason::CompletedBatch)
        );
    }

    // Given: records written by another SDK, Claude Code or Node, with and without another
    // protocol
    // When: each is judged
    // Then: each is a version candidate naming exactly the parts that differ, the matching copy
    // being held to the confirmed position all the same
    #[test]
    fn another_writers_version_is_a_candidate_naming_the_parts_that_differ() {
        let alive = |_: u32| false;
        for (other, fields) in [
            (
                Versions {
                    sdk: "9".into(),
                    ..versions()
                },
                vec![VersionField::Sdk],
            ),
            (
                Versions {
                    claude_code: "9".into(),
                    ..versions()
                },
                vec![VersionField::ClaudeCode],
            ),
            (
                Versions {
                    node: "9".into(),
                    ..versions()
                },
                vec![VersionField::Node],
            ),
            (
                Versions {
                    protocol: PROTOCOL_VERSION + 1,
                    sdk: "9".into(),
                    node: "9".into(),
                    ..versions()
                },
                vec![VersionField::Sdk, VersionField::Node],
            ),
        ] {
            let conversation = &history()[..2];
            let refs: Vec<&Message> = conversation.iter().collect();
            let refusal = settled()
                .judge(
                    &now(&other, &alive),
                    &Evidence {
                        conversation: &refs,
                        seal: None,
                        catalog_change: None,
                        member_switch: false,
                    },
                    || Transcript::Found(confirmed()),
                )
                .unwrap_err();
            assert_eq!(
                refusal.cause,
                candidate_of(Reason::VersionDifference(fields.clone()))
            );
            assert_eq!(refusal.finding(), Some(Finding::VersionDifference(fields)));
        }
    }

    // Given: a refusal for each candidate reason (with and without a catalog difference beside
    // it), and refusals that are no candidate
    // When: the finding a restart's host summary replaces is read from each
    // Then: only a missing copy or another writer's version that stands alone is one; a completed
    // batch, a catalog difference beside either, and every other cause are not
    #[test]
    fn only_a_lone_missing_copy_or_other_version_is_what_a_restart_summary_replaces() {
        use crate::sdk_boundary::{Finding, VersionField};
        let refusal = |cause| refuse(cause, "reason", RECOVER_VERSION);
        let with = |reason: Reason, catalog_changed| {
            refusal(Cause::Candidate(Candidate {
                reason,
                catalog_changed,
            }))
        };
        let fields = vec![VersionField::Sdk, VersionField::Node];
        assert_eq!(
            with(Reason::CopyMissing, false).restart_finding(false),
            Some(Finding::CopyMissing)
        );
        assert_eq!(
            with(Reason::VersionDifference(fields.clone()), false).restart_finding(false),
            Some(Finding::VersionDifference(fields.clone()))
        );
        for reason in [
            Reason::CopyMissing,
            Reason::VersionDifference(fields.clone()),
            Reason::CompletedBatch,
        ] {
            assert_eq!(with(reason, true).restart_finding(false), None);
        }
        // The same restart proving the catalog difference makes it nothing else; a completed batch
        // is never what a restart summary replaces.
        assert_eq!(
            with(Reason::CopyMissing, true).restart_finding(true),
            Some(Finding::CopyMissing)
        );
        assert_eq!(
            with(Reason::VersionDifference(fields.clone()), true).restart_finding(true),
            Some(Finding::VersionDifference(fields))
        );
        assert_eq!(
            with(Reason::CompletedBatch, true).restart_finding(true),
            None
        );
        assert_eq!(
            with(Reason::CompletedBatch, false).restart_finding(false),
            None
        );
        for cause in [
            Cause::CopyUnreadable,
            Cause::ContentAltered,
            Cause::AccountChanged,
            Cause::Composite(vec![
                Cause::AccountChanged,
                candidate_of(Reason::CopyMissing),
            ]),
        ] {
            assert_eq!(refusal(cause).restart_finding(true), None);
        }
    }

    // Given: refusals of each kind, with a saved catalog that can be identified and one that
    // cannot
    // When: the finding a host summary replaces a catalog-only difference for is read
    // Then: only the lone catalog difference of an identifiable saved catalog is one; a catalog
    // difference beside anything else, a candidate, an open wait or an unknown outcome is not
    #[test]
    fn only_a_lone_catalog_difference_of_a_known_catalog_is_what_a_catalog_summary_replaces() {
        use crate::sdk_boundary::Finding;
        let refusal = |cause| refuse(cause, "reason", RECOVER_NEW_RUN);
        assert_eq!(
            refusal(Cause::CatalogChanged).catalog_finding(true),
            Some(Finding::CatalogChanged)
        );
        assert_eq!(refusal(Cause::CatalogChanged).catalog_finding(false), None);
        for reason in [Reason::CopyMissing, Reason::CompletedBatch] {
            for catalog_changed in [false, true] {
                assert_eq!(
                    refusal(Cause::Candidate(Candidate {
                        reason: reason.clone(),
                        catalog_changed,
                    }))
                    .catalog_finding(true),
                    None
                );
            }
        }
        for cause in [
            Cause::Composite(vec![Cause::CatalogChanged, Cause::ContentAltered]),
            Cause::Composite(vec![Cause::AccountChanged, Cause::CatalogChanged]),
            Cause::Composite(vec![Cause::CatalogChanged, Cause::SettingsChanged]),
            Cause::SealedWait {
                results_confirmed: true,
            },
            Cause::OutcomeUnknown,
            Cause::UntrustedTail,
            Cause::ContentAltered,
            Cause::AccountChanged,
            Cause::HostHistoryChanged,
        ] {
            assert_eq!(refusal(cause).catalog_finding(true), None);
        }
    }

    // Given: the completed-batch candidate, with and without a differing catalog, and the calls
    // the record holds open against the calls the host names
    // When: the finding a restart that names its batch replaces the record for is read
    // Then: only the candidate whose open calls are exactly the host's, in its order, is one, and a
    // catalog difference only when the restart proves it; no other cause is
    #[test]
    fn a_finished_batch_is_a_finding_only_for_the_calls_the_host_names_in_order() {
        use crate::sdk_boundary::Finding;
        let refusal = |cause| refuse(cause, "reason", RECOVER_COMPLETED);
        let with = |reason: Reason, catalog_changed| {
            refusal(Cause::Candidate(Candidate {
                reason,
                catalog_changed,
            }))
        };
        let calls = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        let batch = calls(&["a", "b"]);
        let batch_finding = |refusal: &Refusal, pending: &[&str], proven| {
            refusal.completed_batch_finding(&calls(pending), &batch, proven)
        };
        let done = with(Reason::CompletedBatch, false);
        assert_eq!(
            batch_finding(&done, &["a", "b"], false),
            Some(Finding::CompletedBatch)
        );
        for other in [
            &["b", "a"][..],
            &["a"],
            &["a", "b", "c"],
            &["a", "a"],
            &["x", "y"],
            &[],
        ] {
            assert_eq!(batch_finding(&done, other, true), None, "{other:?}");
        }
        let beside_catalog = with(Reason::CompletedBatch, true);
        assert_eq!(batch_finding(&beside_catalog, &["a", "b"], false), None);
        assert_eq!(
            batch_finding(&beside_catalog, &["a", "b"], true),
            Some(Finding::CompletedBatch)
        );
        for cause in [
            Cause::OutcomeUnknown,
            Cause::HostHistoryChanged,
            Cause::BatchMismatch(BatchFault::ResultsReordered),
            Cause::UnexplainedNoSdk,
            Cause::Composite(vec![
                Cause::AccountChanged,
                candidate_of(Reason::CompletedBatch),
            ]),
        ] {
            assert_eq!(batch_finding(&refusal(cause), &["a", "b"], true), None);
        }
        for reason in [Reason::CopyMissing, Reason::VersionDifference(Vec::new())] {
            assert_eq!(batch_finding(&with(reason, false), &["a", "b"], true), None);
        }
    }

    // Given: a record whose transcript copy is truly absent, and others where the copy cannot
    // be read or listed
    // When: each is judged
    // Then: only the absent copy is a candidate; a failure to look is a refusal of its own
    #[test]
    fn a_truly_missing_copy_is_a_candidate_and_an_io_failure_is_not() {
        let b = settled();
        let conversation = &history()[..2];
        let missing = judge_plain_with(&b, conversation, Transcript::Missing);
        assert_eq!(missing, candidate_of(Reason::CopyMissing));
        assert_eq!(
            judge_plain_with(&b, conversation, Transcript::Unreadable("EACCES".into())),
            Cause::CopyUnreadable
        );
        let refusal = judged(
            &b,
            &now(&versions(), &|_| false),
            conversation,
            None,
            Transcript::Missing,
        )
        .unwrap_err();
        assert_eq!(refusal.finding(), Some(Finding::CopyMissing));
        let unreadable = judged(
            &b,
            &now(&versions(), &|_| false),
            conversation,
            None,
            Transcript::Unreadable("EACCES".into()),
        )
        .unwrap_err();
        assert_eq!(unreadable.finding(), None);
    }

    #[test]
    fn a_missing_copy_does_not_excuse_an_incomplete_confirmed_position() {
        let conversation = &history()[..2];
        for field in ["fingerprint", "opaque"] {
            let mut binding = settled();
            let sdk = binding.sdk.as_mut().unwrap();
            match field {
                "fingerprint" => sdk.fingerprint.clear(),
                "opaque" => sdk.opaque.clear(),
                _ => unreachable!(),
            }
            assert_eq!(
                judge_plain_with(&binding, conversation, Transcript::Missing),
                Cause::SdkPositionUnrecorded,
                "{field}"
            );
        }
    }

    fn judge_plain_with(b: &Binding, conversation: &[Message], transcript: Transcript) -> Cause {
        let v = versions();
        let alive = |_: u32| false;
        cause(judged(b, &now(&v, &alive), conversation, None, transcript))
    }

    // Given: a transcript copy that is absent, empty of the session's file, undecodable, or
    // in a directory that cannot be listed
    // When: it is read from disk
    // Then: an absent path is Missing; a file that cannot be read, and a directory that cannot be
    // listed, are Unreadable and never read as "missing"
    #[test]
    fn reading_the_copy_tells_an_absent_file_from_one_that_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_transcript(dir.path(), "s"), Transcript::Missing);
        let projects = dir.path().join("projects");
        std::fs::create_dir_all(projects.join("-work")).unwrap();
        assert_eq!(read_transcript(dir.path(), "s"), Transcript::Missing);
        std::fs::write(projects.join("-work").join("s.jsonl"), [0xff, 0xfe]).unwrap();
        assert!(matches!(
            read_transcript(dir.path(), "s"),
            Transcript::Unreadable(_)
        ));
        std::fs::remove_file(projects.join("-work").join("s.jsonl")).unwrap();
        // Something that is not a file where the copy should be is no absent copy either.
        std::fs::create_dir(projects.join("-work").join("s.jsonl")).unwrap();
        assert!(matches!(
            read_transcript(dir.path(), "s"),
            Transcript::Unreadable(_)
        ));
        std::fs::remove_dir(projects.join("-work").join("s.jsonl")).unwrap();
        // A listing that fails for a reason other than absence.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(0o000)).unwrap();
        let listable = std::fs::read_dir(&projects).is_ok();
        let found = read_transcript(dir.path(), "s");
        std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !listable {
            assert!(matches!(found, Transcript::Unreadable(_)), "{found:?}");
        }
    }

    // Given: the refusals of a run with history but no record, and of a record the host went
    // past with input the session did not produce (the two T4 routes)
    // When: their causes are read
    // Then: each is its own cause, neither is a summary candidate, and neither reports a finding
    #[test]
    fn the_two_t4_routes_are_their_own_causes_and_never_candidates() {
        let none = missing_record("run-1");
        let tail = stale_record("run-1", "x");
        assert_eq!(none.cause, Cause::NoRecord);
        assert_eq!(tail.cause, Cause::UntrustedTail);
        for refusal in [none, tail] {
            assert!(!refusal.cause.is_candidate());
            assert_eq!(refusal.finding(), None);
            assert!(!refusal.recovery.is_empty());
        }
    }

    // Given: a record of another version, judged against a copy that is missing, unreadable,
    // altered, a lost tail or matching; and records that name no version or no session
    // When: each is judged
    // Then: the copy is held to the confirmed position beside the version difference, so only the
    // matching copy leaves the version as the one candidate; a record that names no version is
    // no "other version" and one that names no session is refused whatever else is true
    #[test]
    fn a_version_difference_still_holds_the_copy_to_the_position_and_the_record_to_be_complete() {
        let alive = |_: u32| false;
        let other_writer = Versions {
            claude_code: "9".into(),
            ..versions()
        };
        let conversation = history()[..2].to_vec();
        let version = candidate_of(Reason::VersionDifference(vec![VersionField::ClaudeCode]));
        let run = |b: &Binding, v: &Versions, transcript: Transcript| {
            judged(b, &now(v, &alive), &conversation, None, transcript)
                .unwrap_err()
                .cause
        };
        assert_eq!(
            run(&settled(), &other_writer, Transcript::Found(confirmed())),
            version
        );
        let mut altered = confirmed();
        altered.fingerprint = "other-fp".into();
        for (transcript, other) in [
            (Transcript::Missing, candidate_of(Reason::CopyMissing)),
            (
                Transcript::Unreadable("denied".into()),
                Cause::CopyUnreadable,
            ),
            (Transcript::Found(altered), Cause::ContentAltered),
        ] {
            assert_eq!(
                run(&settled(), &other_writer, transcript),
                Cause::Composite(vec![version.clone(), other])
            );
        }
        let mut shorter = confirmed();
        shorter.assistant_messages -= 1;
        shorter.entries -= 1;
        assert_eq!(
            run(&settled(), &other_writer, Transcript::Found(shorter)),
            Cause::Composite(vec![version.clone(), Cause::TailMissing])
        );
        for blank in [
            Versions {
                sdk: String::new(),
                ..versions()
            },
            Versions {
                claude_code: String::new(),
                ..versions()
            },
            Versions {
                node: String::new(),
                ..versions()
            },
            Versions {
                sdk: " ".into(),
                ..versions()
            },
            Versions {
                claude_code: "\t".into(),
                ..versions()
            },
            Versions {
                node: " \n".into(),
                ..versions()
            },
        ] {
            let mut unrecorded = settled();
            unrecorded.versions = blank;
            assert_eq!(
                run(&unrecorded, &versions(), Transcript::Found(confirmed())),
                Cause::VersionUnrecorded
            );
        }
        for name in ["", " ", "\t\n"] {
            let mut no_session = settled();
            no_session.session_id = name.into();
            assert_eq!(
                run(&no_session, &versions(), Transcript::Found(confirmed())),
                Cause::SessionUnrecorded
            );
        }
        // The copy is the session's own: a record that names another one is refused, and the one
        // that names itself (what a host summary writes) is not.
        let mut elsewhere = settled();
        elsewhere.home = Some(format!("{}-other", elsewhere.session_id));
        assert_eq!(
            run(&elsewhere, &versions(), Transcript::Found(confirmed())),
            Cause::SessionUnrecorded
        );
        for home in [String::new(), " ".into()] {
            let mut blank = settled();
            blank.home = Some(home);
            assert_eq!(
                run(&blank, &versions(), Transcript::Found(confirmed())),
                Cause::SessionUnrecorded
            );
        }
        let mut own = settled();
        own.home = Some(own.session_id.clone());
        assert!(
            judged(
                &own,
                &now(&versions(), &alive),
                &conversation,
                None,
                Transcript::Found(confirmed())
            )
            .is_ok()
        );
    }

    // Given: another version together with each of another account, profile, model, a rewritten
    // host history, a second candidate, and a lone catalog difference
    // When: each is judged
    // Then: a version alone (or with only a catalog difference) is a candidate; anything else
    // that differs makes it a composite that names every cause and is no candidate
    #[test]
    fn a_candidate_with_another_difference_is_a_composite_and_no_candidate() {
        let alive = |_: u32| false;
        let other_writer = Versions {
            claude_code: "9".into(),
            ..versions()
        };
        let conversation = history()[..2].to_vec();
        let version = candidate_of(Reason::VersionDifference(vec![VersionField::ClaudeCode]));
        let run = |b: &Binding, v: &Versions, conversation: &[Message]| {
            judged(
                b,
                &now(v, &alive),
                conversation,
                None,
                Transcript::Found(confirmed()),
            )
        };
        let mut account = settled();
        account.account = "acct-b".into();
        let refusal = run(&account, &other_writer, &conversation).unwrap_err();
        assert_eq!(
            refusal.cause,
            Cause::Composite(vec![Cause::AccountChanged, version.clone()])
        );
        assert_eq!(refusal.finding(), None);
        assert!(refusal.reason.contains("account"), "{}", refusal.reason);
        let mut profile = settled();
        profile.profile = "other".into();
        assert!(matches!(
            run(&profile, &other_writer, &conversation).unwrap_err().cause,
            Cause::Composite(causes) if causes.contains(&Cause::ProfileChanged)
        ));
        let mut model = settled();
        model.model = "n".into();
        assert!(matches!(
            run(&model, &other_writer, &conversation).unwrap_err().cause,
            Cause::Composite(causes) if causes.contains(&Cause::SettingsChanged)
        ));
        let mut rewritten = conversation.clone();
        rewritten[0] = text(Role::User, "edited");
        assert!(matches!(
            run(&settled(), &other_writer, &rewritten).unwrap_err().cause,
            Cause::Composite(causes) if causes.contains(&Cause::HostHistoryChanged)
        ));
        // Two candidate reasons together are not one candidate.
        let refusal = run(&open(), &other_writer, &history()).unwrap_err();
        assert_eq!(
            refusal.cause,
            Cause::Composite(vec![version.clone(), candidate_of(Reason::CompletedBatch)])
        );
        // A catalog difference alone is its own refusal; beside one candidate it is a flag.
        let mut catalog = settled();
        catalog.catalog_digest = "other".into();
        assert_eq!(
            run(&catalog, &versions(), &conversation).unwrap_err().cause,
            Cause::CatalogChanged
        );
        let refusal = run(&catalog, &other_writer, &conversation).unwrap_err();
        assert_eq!(
            refusal.cause,
            Cause::Candidate(Candidate {
                reason: Reason::VersionDifference(vec![VersionField::ClaudeCode]),
                catalog_changed: true,
            })
        );
        let copy_missing = judged(
            &catalog,
            &now(&versions(), &alive),
            &conversation,
            None,
            Transcript::Missing,
        )
        .unwrap_err();
        assert_eq!(
            copy_missing.cause,
            Cause::Candidate(Candidate {
                reason: Reason::CopyMissing,
                catalog_changed: true,
            })
        );
        // Neither catalog nor a candidate: the catalog stays a refusal beside a blocker.
        let mut both = catalog.clone();
        both.account = "acct-b".into();
        assert!(matches!(
            run(&both, &versions(), &conversation).unwrap_err().cause,
            Cause::Composite(causes) if causes == vec![Cause::AccountChanged, Cause::CatalogChanged]
        ));
    }

    // Given: a copy that is the confirmed one with its tail lost, with entries appended, with
    // an entry altered under the same IDs, with only its opaque blocks different, and one that was
    // both cut and extended
    // When: each is compared to the position the host confirmed
    // Then: each is its own cause, and none is a candidate
    #[test]
    fn a_copy_that_is_not_the_confirmed_one_is_told_apart_by_where_it_differs() {
        let c = confirmed();
        let with = |edit: &dyn Fn(&mut SdkPosition)| {
            let mut found = c.clone();
            found.fingerprint = "another-fp".into();
            edit(&mut found);
            found
        };
        let lost_message = with(&|p| {
            p.assistant_messages = 1;
            p.entries = 2;
            p.last_assistant_id = Some("msg_1".into());
        });
        let lost_block = {
            let mut p = c.clone();
            p.last_blocks = 0;
            p.fingerprint = "another-fp".into();
            p
        };
        let appended_entry = with(&|p| p.entries = 5);
        let altered = with(&|_| {});
        let opaque = with(&|p| p.opaque = "another-opaque".into());
        let rewritten = with(&|p| {
            p.entries = 5;
            p.last_blocks = 0;
        });
        for (found, expected) in [
            (lost_message, Cause::TailMissing),
            (lost_block, Cause::TailMissing),
            (appended_entry, Cause::TailAppended),
            (altered, Cause::ContentAltered),
            (opaque, Cause::OpaqueMismatch),
            (rewritten, Cause::ContentAltered),
        ] {
            let cause = judge_plain_with(
                &settled(),
                &history()[..2],
                Transcript::Found(found.clone()),
            );
            assert_eq!(cause, expected, "{found:?}");
            assert!(!cause.is_candidate());
        }
    }

    // Given: real transcripts of a turn with an opaque block, damaged in one way each
    // When: their positions are compared to the intact one
    // Then: the position tells a lost tail, an appended entry, an altered entry and a different
    // opaque block apart, each from the same intact copy
    #[test]
    fn the_position_of_a_real_copy_names_where_a_damaged_one_differs() {
        let thinking = r#"{"type":"assistant","uuid":"a2","message":{"id":"msg_2","role":"assistant","content":[{"type":"thinking","thinking":"mm"}]}}"#;
        let answer = r#"{"type":"assistant","uuid":"a3","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"answer"}]}}"#;
        let intact = position_of(&transcript(&[USER_1, ASSISTANT_1, thinking, answer])).unwrap();
        assert_eq!(
            (
                intact.entries,
                intact.last_blocks,
                intact.assistant_messages
            ),
            (4, 2, 2)
        );
        let judge_copy =
            |lines: &[&str]| mismatch(&position_of(&transcript(lines)).unwrap(), &intact);
        assert_eq!(
            judge_copy(&[USER_1, ASSISTANT_1, thinking]),
            Cause::TailMissing,
            "the last response lost a block line"
        );
        assert_eq!(
            judge_copy(&[USER_1, ASSISTANT_1]),
            Cause::TailMissing,
            "the last response is gone"
        );
        let appended = r#"{"type":"user","uuid":"u9","message":{"role":"user","content":"x"}}"#;
        assert_eq!(
            judge_copy(&[USER_1, ASSISTANT_1, thinking, answer, appended]),
            Cause::TailAppended
        );
        let edited = answer.replace("answer", "ANSWER");
        assert_eq!(
            judge_copy(&[USER_1, ASSISTANT_1, thinking, &edited]),
            Cause::ContentAltered
        );
        let other_thinking = thinking.replace("mm", "nn");
        assert_eq!(
            judge_copy(&[USER_1, ASSISTANT_1, &other_thinking, answer]),
            Cause::OpaqueMismatch
        );
        let redacted = r#"{"type":"assistant","uuid":"a2","message":{"id":"msg_2","role":"assistant","content":[{"type":"redacted_thinking","data":"blob"}]}}"#;
        assert_eq!(
            judge_copy(&[USER_1, ASSISTANT_1, redacted, answer]),
            Cause::OpaqueMismatch
        );
    }

    // Given: a refusal for each cause of a copy that cannot be trusted, alone and beside other
    // causes, and refusals that are none of them
    // When: the finding a restart's host summary replaces a record for is read from each
    // Then: only one such cause alone, or beside a differing tool catalog whose saved side can be
    // identified, is a finding; a copy longer than the confirmed position, another writer's
    // version, any other difference and every other cause are not
    #[test]
    fn only_one_untrusted_copy_alone_or_beside_a_known_catalog_is_a_copy_finding() {
        use crate::sdk_boundary::{CopyFault, Finding, VersionField};
        let refusal = |cause| refuse(cause, "reason", RECOVER_NEW_RUN);
        let faults = [
            (Cause::CopyUnreadable, CopyFault::Unreadable),
            (Cause::TailMissing, CopyFault::TailMissing),
            (Cause::ContentAltered, CopyFault::ContentAltered),
            (Cause::OpaqueMismatch, CopyFault::OpaqueMismatch),
        ];
        for (cause, fault) in faults {
            let expected = Some(Finding::CopyDiverged(fault));
            for known in [false, true] {
                assert_eq!(refusal(cause.clone()).copy_finding(known), expected);
            }
            let beside = |other: &Cause| {
                [
                    Cause::Composite(vec![other.clone(), cause.clone()]),
                    Cause::Composite(vec![cause.clone(), other.clone()]),
                ]
            };
            for composite in beside(&Cause::CatalogChanged) {
                assert_eq!(refusal(composite.clone()).copy_finding(true), expected);
                assert_eq!(refusal(composite).copy_finding(false), None);
            }
            for other in [
                candidate_of(Reason::VersionDifference(vec![VersionField::Sdk])),
                candidate_of(Reason::CopyMissing),
                Cause::AccountChanged,
                Cause::SettingsChanged,
                Cause::UntrustedTail,
                Cause::TailAppended,
            ] {
                for composite in beside(&other) {
                    for known in [false, true] {
                        assert_eq!(refusal(composite.clone()).copy_finding(known), None);
                    }
                }
            }
            let three = Cause::Composite(vec![
                Cause::CatalogChanged,
                cause.clone(),
                Cause::UntrustedTail,
            ]);
            assert_eq!(refusal(three).copy_finding(true), None);
        }
        for cause in [
            Cause::TailAppended,
            Cause::Composite(vec![Cause::CatalogChanged, Cause::TailAppended]),
            candidate_of(Reason::CopyMissing),
            candidate_of(Reason::VersionDifference(vec![VersionField::Node])),
            candidate_of(Reason::CompletedBatch),
            Cause::CatalogChanged,
            Cause::SealedWait {
                results_confirmed: true,
            },
            Cause::OutcomeUnknown,
            Cause::RequestUnknown,
            Cause::FirstRequestUnknown,
            Cause::AwaitingFirstRequest,
            Cause::HostHistoryChanged,
            Cause::HostBehindRecord,
            Cause::NoRecord,
        ] {
            for known in [false, true] {
                assert_eq!(
                    refusal(cause.clone()).copy_finding(known),
                    None,
                    "{cause:?}"
                );
            }
        }
    }

    // Given: a record with a confirmed position taken from a real transcript, and copies of that
    // transcript cut, altered, with other opaque blocks, unreadable and extended
    // When: each is judged in full, alone and with one more thing wrong or unfinished
    // Then: the four untrusted copies are a copy finding and the extended one is not; with another
    // account, profile, setting, writer's version, session, home, holder, turn in flight, awaited
    // request or unanswered call none is, and the transcript is not read when the judgement
    // already says no; a position that is not of the form a copy is written from is never
    // well formed, whatever the judgement found
    #[test]
    fn a_copy_finding_follows_only_the_full_judgement_of_a_record_with_nothing_unfinished() {
        use crate::provider::claude_agent_sdk::intent::{Awaiting, IntentKey, TreeRecord};
        use crate::sdk_boundary::{CopyFault, Finding};
        let thinking = r#"{"type":"assistant","uuid":"a2","message":{"id":"msg_2","role":"assistant","content":[{"type":"thinking","thinking":"mm"}]}}"#;
        let answer = r#"{"type":"assistant","uuid":"a3","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"answer"}]}}"#;
        let appended = r#"{"type":"user","uuid":"u9","message":{"role":"user","content":"x"}}"#;
        let position = |lines: &[&str]| position_of(&transcript(lines)).unwrap();
        let intact = position(&[USER_1, ASSISTANT_1, thinking, answer]);
        let catalog = super::super::convert::digest(&["catalog"]);
        let record = Binding {
            catalog_digest: catalog.clone(),
            sdk: Some(intact.clone()),
            ..settled()
        };
        assert!(record.holds_nothing_unfinished() && record.sdk_position_well_formed());
        let untrusted = |lines: &[&str]| Transcript::Found(position(lines));
        let edited = answer.replace("answer", "ANSWER");
        let other_thinking = thinking.replace("mm", "nn");
        let copies = [
            (
                untrusted(&[USER_1, ASSISTANT_1, thinking, &edited]),
                Some(CopyFault::ContentAltered),
            ),
            (
                untrusted(&[USER_1, ASSISTANT_1, thinking]),
                Some(CopyFault::TailMissing),
            ),
            (
                untrusted(&[USER_1, ASSISTANT_1, &other_thinking, answer]),
                Some(CopyFault::OpaqueMismatch),
            ),
            (
                Transcript::Unreadable("EACCES".into()),
                Some(CopyFault::Unreadable),
            ),
            (
                untrusted(&[USER_1, ASSISTANT_1, thinking, answer, appended]),
                None,
            ),
        ];
        let conversation = history()[..2].to_vec();
        let refs: Vec<&Message> = conversation.iter().collect();
        let v = versions();
        let other_version = Versions {
            sdk: "9".into(),
            ..versions()
        };
        let alive = |_: u32| false;
        let live = |_: u32| true;
        let base_now = || Current {
            catalog_digest: &catalog,
            ..now(&v, &alive)
        };
        let base = base_now();
        let reads = std::cell::Cell::new(0_u32);
        let judge = |b: &Binding, current: &Current<'_>, found: &Transcript| {
            reads.set(0);
            let refusal = b
                .judge(
                    current,
                    &Evidence {
                        conversation: &refs,
                        seal: None,
                        catalog_change: None,
                        member_switch: false,
                    },
                    || {
                        reads.set(reads.get() + 1);
                        found.clone()
                    },
                )
                .unwrap_err();
            (refusal, reads.get())
        };
        for (found, fault) in &copies {
            let (refusal, read) = judge(&record, &base, found);
            assert_eq!(read, 1);
            assert_eq!(
                refusal.copy_finding(true),
                fault.map(Finding::CopyDiverged),
                "{found:?}"
            );
        }
        let awaiting = |sent: bool| Awaiting {
            key: IntentKey::of("ckpt", &[], &[]),
            tree: TreeRecord::of(None),
            sent,
        };
        let awaited = |sent: bool| Binding {
            awaiting: Some(awaiting(sent)),
            host: HostPosition {
                messages: 0,
                fingerprint: fingerprint_of(&[]),
            },
            ..record.clone()
        };
        let variants: Vec<(&str, Binding, Current<'_>, u32)> = vec![
            (
                "account",
                record.clone(),
                Current {
                    account: "acct-b",
                    ..now(&v, &alive)
                },
                0,
            ),
            (
                "profile",
                record.clone(),
                Current {
                    profile: "other",
                    ..now(&v, &alive)
                },
                0,
            ),
            (
                "model",
                record.clone(),
                Current {
                    model: "other",
                    ..now(&v, &alive)
                },
                0,
            ),
            (
                "version",
                record.clone(),
                Current {
                    versions: &other_version,
                    ..now(&v, &alive)
                },
                1,
            ),
            (
                "session",
                Binding {
                    session_id: String::new(),
                    ..record.clone()
                },
                base_now(),
                0,
            ),
            (
                "home",
                Binding {
                    home: Some("another".into()),
                    ..record.clone()
                },
                base_now(),
                0,
            ),
            (
                "holder",
                Binding {
                    holder: 7,
                    ..record.clone()
                },
                Current {
                    holder_alive: &live,
                    ..base_now()
                },
                0,
            ),
            (
                "in flight",
                Binding {
                    in_flight: Some(InFlight { turn: 1 }),
                    ..record.clone()
                },
                base_now(),
                0,
            ),
            ("awaited, not sent", awaited(false), base_now(), 0),
            ("awaited, sent", awaited(true), base_now(), 0),
            (
                "unanswered call",
                Binding {
                    pending: vec!["call-1".into()],
                    ..record.clone()
                },
                base_now(),
                0,
            ),
        ];
        for (name, binding, current, expected_reads) in &variants {
            for (found, fault) in &copies[..4] {
                let (refusal, read) = judge(binding, current, found);
                assert_eq!(read, *expected_reads, "{name}: transcript reads");
                if *name == "version" {
                    // Another writer's version stays a refusal beside any copy difference.
                    assert!(matches!(refusal.cause, Cause::Composite(_)), "{name}");
                }
                assert_eq!(
                    refusal.copy_finding(true),
                    None,
                    "{name}: {fault:?} beside another difference"
                );
            }
        }
        // The position is held to the form a copy is written from, whatever the judgement says.
        type Breaker<'a> = (&'a str, &'a dyn Fn(&mut Binding));
        let breakers: [Breaker<'_>; 7] = [
            ("fingerprint", &|b| {
                b.sdk.as_mut().unwrap().fingerprint = "not-a-digest".into();
            }),
            ("opaque", &|b| {
                b.sdk.as_mut().unwrap().opaque = "not-a-digest".into();
            }),
            ("catalog", &|b| b.catalog_digest = "not-a-digest".into()),
            ("no last id", &|b| {
                b.sdk.as_mut().unwrap().last_assistant_id = None;
            }),
            ("empty last id", &|b| {
                b.sdk.as_mut().unwrap().last_assistant_id = Some(String::new());
            }),
            ("no assistant message", &|b| {
                b.sdk.as_mut().unwrap().assistant_messages = 0;
            }),
            ("fewer entries than assistant messages", &|b| {
                b.sdk.as_mut().unwrap().entries = 1;
            }),
        ];
        for (name, break_it) in breakers {
            let mut broken = record.clone();
            break_it(&mut broken);
            let current = Current {
                catalog_digest: &broken.catalog_digest,
                ..now(&v, &alive)
            };
            let (refusal, _) = judge(&broken, &current, &copies[0].0);
            assert!(
                !broken.sdk_position_well_formed(),
                "{name}: {:?}",
                refusal.cause
            );
        }
    }

    // Given: every way a record can hold something unfinished, and one that holds nothing
    // When: it is asked whether it holds nothing unfinished
    // Then: a turn in flight, an awaited first request (started or not, answered or not), an
    // unanswered call and a missing SDK position each make it false
    #[test]
    fn holds_nothing_unfinished_refuses_every_open_record() {
        use crate::provider::claude_agent_sdk::intent::{Awaiting, IntentKey, TreeRecord};
        assert!(settled().holds_nothing_unfinished());
        let awaiting = |sent: bool| Awaiting {
            key: IntentKey::of("ckpt", &[], &[]),
            tree: TreeRecord::of(None),
            sent,
        };
        for open in [
            Binding {
                in_flight: Some(InFlight { turn: 1 }),
                ..settled()
            },
            Binding {
                awaiting: Some(awaiting(false)),
                ..settled()
            },
            // The host holds the answer to a started first request, which `judge` lets through.
            Binding {
                awaiting: Some(awaiting(true)),
                ..settled()
            },
            Binding {
                pending: vec!["call-1".into()],
                ..settled()
            },
            Binding {
                sdk: None,
                ..settled()
            },
            open(),
        ] {
            assert!(!open.holds_nothing_unfinished(), "{open:?}");
        }
    }

    // Given: a record with neither an unanswered call nor a confirmed SDK position
    // When: it is judged
    // Then: it is the unexplained case, none of the cases of an open batch and no candidate
    #[test]
    fn a_missing_sdk_position_with_no_unanswered_call_is_unexplained() {
        let mut b = settled();
        b.sdk = None;
        assert_eq!(
            judge_plain_with(&b, &history()[..2], Transcript::Found(confirmed())),
            Cause::UnexplainedNoSdk
        );
    }

    // Given: a live foreign owner, a dead one, our own pid, and a record of another format or run
    // When: each is judged
    // Then: a live foreign owner, another format and another run each end the judgement as their
    // own cause; a dead or own owner does not
    #[test]
    fn ownership_ends_the_judgement_before_anything_else_is_looked_at() {
        let v = versions();
        let conversation = &history()[..2];
        let held = |holder: u32, alive: &(dyn Fn(u32) -> bool + Sync)| {
            let mut b = settled();
            b.holder = holder;
            judged(
                &b,
                &now(&v, alive),
                conversation,
                None,
                Transcript::Found(confirmed()),
            )
        };
        assert_eq!(cause(held(77, &|pid| pid == 77)), Cause::ForeignHolder);
        assert!(held(77, &|_| false).is_ok());
        assert!(held(10, &|_| true).is_ok(), "our own pid");
        assert!(
            held(0, &|_| true).is_ok(),
            "a released record has no holder, whoever is alive"
        );
        let mut other = settled();
        other.format = BINDING_FORMAT + 1;
        assert_eq!(cause(judge_plain(&other, conversation)), Cause::OtherFormat);
        let mut other = settled();
        other.run_id = "run-2".into();
        assert_eq!(cause(judge_plain(&other, conversation)), Cause::OtherRun);
    }

    // Given: a record of a settled turn that a normal turn was recorded as being sent on (in_flight),
    //        beside every difference a summary or a catalog proof carries, and a live foreign owner
    // When: it is judged, with a missing copy, another writer's version or a changed catalog
    // Then: it is refused as a request of unknown outcome before the transcript is read, never as
    //       a candidate a summary or a restart proof could carry; the owner's check still comes first
    #[test]
    fn a_record_with_a_turn_in_flight_is_refused_before_anything_else_is_looked_at() {
        let conversation = &history()[..2];
        let sent = Binding {
            in_flight: Some(InFlight { turn: 2 }),
            ..settled()
        };
        let v = versions();
        let alive = |_: u32| false;
        let refuse_with =
            |record: &Binding, current: &Current<'_>, change: Option<CatalogChange<'_>>| {
                let refs: Vec<&Message> = conversation.iter().collect();
                record
                    .judge(
                        current,
                        &Evidence {
                            conversation: &refs,
                            seal: None,
                            catalog_change: change,
                            member_switch: false,
                        },
                        || panic!("the transcript is not read for a turn of unknown outcome"),
                    )
                    .expect_err("refused")
            };
        // The first turn of a session started from nothing: no position, no turn answered.
        let first = Binding {
            sdk: None,
            turns: 0,
            in_flight: Some(InFlight { turn: 1 }),
            ..settled()
        };
        assert_eq!(
            refuse_with(&first, &now(&v, &alive), None).cause,
            Cause::RequestUnknown,
            "the missing position is not what refuses it"
        );
        let refusal = refuse_with(&sent, &now(&v, &alive), None);
        assert_eq!(refusal.cause, Cause::RequestUnknown);
        assert!(!refusal.cause.is_candidate());
        assert!(refusal.restart_finding(true).is_none());
        assert!(refusal.completed_batch_finding(&[], &[], true).is_none());
        assert!(!refusal.is_confirmed_sealed_wait(true));
        let other_writer = Versions {
            node: "other-node".into(),
            ..versions()
        };
        assert_eq!(
            refuse_with(&sent, &now(&other_writer, &alive), None).cause,
            Cause::RequestUnknown,
            "another writer's version is not a candidate beside it"
        );
        let proven = CatalogChange {
            old: "cat-old",
            new: "cat",
        };
        let changed = Binding {
            catalog_digest: "cat-old".into(),
            ..sent.clone()
        };
        assert_eq!(
            refuse_with(&changed, &now(&v, &alive), Some(proven)).cause,
            Cause::RequestUnknown,
            "a proven catalog change does not carry it"
        );
        let missing = judged(
            &sent,
            &now(&v, &alive),
            conversation,
            None,
            Transcript::Missing,
        );
        assert_eq!(cause(missing), Cause::RequestUnknown);
        let foreign = Binding {
            holder: 77,
            ..sent.clone()
        };
        let alive_77 = |pid: u32| pid == 77;
        assert_eq!(
            refuse_with(&foreign, &now(&v, &alive_77), None).cause,
            Cause::ForeignHolder,
            "the owner's check comes first"
        );
        assert!(judge_plain(&settled(), conversation).is_ok());
    }

    // Given: a record with and without a turn in flight
    // When: it is written and read back, and a record of an earlier build is read
    // Then: nothing is written without one (the bytes of every earlier record), a missing field is
    //       read as none and a set one round-trips
    #[test]
    fn the_turn_in_flight_is_written_only_when_there_is_one() {
        let settled_json = serde_json::to_value(settled()).unwrap();
        assert!(settled_json.get("in_flight").is_none());
        let back: Binding = serde_json::from_value(settled_json).unwrap();
        assert_eq!(back, settled());
        let sent = Binding {
            in_flight: Some(InFlight { turn: 3 }),
            ..settled()
        };
        let json = serde_json::to_value(&sent).unwrap();
        assert_eq!(json["in_flight"]["turn"], 3);
        assert_eq!(serde_json::from_value::<Binding>(json).unwrap(), sent);
    }

    fn evidence(digest: &str) -> CatalogEvidence {
        CatalogEvidence {
            catalog_digest: digest.into(),
            key: "key".into(),
            body: serde_json::json!({"format": 1, "build": "a"}),
        }
    }

    // Given: a record with and without catalog evidence
    // When: it is written and read back, and a record of an earlier build is read
    // Then: nothing is written without evidence (the bytes of every earlier record), a missing
    //       field is read as none, evidence round-trips, and evidence with a field it does not know
    //       is not read
    #[test]
    fn catalog_evidence_is_written_only_when_there_is_some() {
        let plain = serde_json::to_value(settled()).unwrap();
        assert!(plain.get("catalog_evidence").is_none());
        assert_eq!(serde_json::from_value::<Binding>(plain).unwrap(), settled());
        let with = Binding {
            catalog_evidence: Some(evidence("cat")),
            ..settled()
        };
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json["catalog_evidence"]["catalog_digest"], "cat");
        assert_eq!(
            serde_json::from_value::<Binding>(json.clone()).unwrap(),
            with
        );
        let mut unknown = json;
        unknown["catalog_evidence"]["extra"] = serde_json::json!(1);
        assert!(serde_json::from_value::<Binding>(unknown).is_err());
    }

    // Given: a record
    // When: its token is taken after a round trip through its file form, and after each field the
    //       claim is derived from changes (the session, the confirmed positions, the turn counter,
    //       the holder, the evidence)
    // Then: a round trip does not change it, every change does, and so a claim derived from one
    //       record is not honoured for another
    #[test]
    fn the_token_of_a_record_follows_the_whole_record() {
        let base = Binding {
            catalog_evidence: Some(evidence("cat")),
            ..settled()
        };
        let again: Binding = serde_json::from_slice(&serde_json::to_vec(&base).unwrap()).unwrap();
        assert_eq!(base.token(), again.token());
        let mut other_sdk = base.clone();
        other_sdk.sdk.as_mut().unwrap().entries += 1;
        let mut other_host = base.clone();
        other_host.host.messages += 1;
        let variants = [
            Binding {
                session_id: "s2".into(),
                ..base.clone()
            },
            other_sdk,
            other_host,
            Binding {
                turns: base.turns + 1,
                ..base.clone()
            },
            Binding {
                holder: 5,
                ..base.clone()
            },
            Binding {
                catalog_evidence: Some(evidence("cat-2")),
                ..base.clone()
            },
            Binding {
                catalog_evidence: None,
                ..base.clone()
            },
        ];
        for variant in &variants {
            assert_ne!(base.token(), variant.token(), "{variant:?}");
        }
    }

    // Given: a runtime's restored fact derived from a record, and records that are not that one
    // When: the fact is held against each
    // Then: only the record it was derived from (and whose session was sent the old catalog the
    //       fact names) takes the change; another session, a changed record, another old catalog
    //       or a fact that names no change of build prove nothing
    #[test]
    fn a_restored_fact_proves_a_change_only_for_the_record_it_was_derived_from() {
        use crate::sdk_boundary::{RestartFact, RestoredFact};
        let record = Binding {
            catalog_evidence: Some(evidence("cat")),
            ..settled()
        };
        let fact = |record: &Binding, old: &str| RestoredFact {
            restart: RestartFact {
                old_build: Some("a".into()),
                new_build: Some("b".into()),
                old_catalog: Some("fa".into()),
                new_catalog: Some("fb".into()),
                old_effective: Some(old.into()),
                new_effective: Some("new".into()),
            },
            evidence: record.token(),
        };
        let proven = fact(&record, "cat");
        assert_eq!(record.restored_change(&proven), Some(&proven.restart));
        let other_session = Binding {
            session_id: "s2".into(),
            ..record.clone()
        };
        let moved = Binding {
            turns: 2,
            ..record.clone()
        };
        for other in [other_session, moved] {
            assert_eq!(other.restored_change(&proven), None, "{other:?}");
        }
        let wrong_old = fact(&record, "not-cat");
        assert_eq!(record.restored_change(&wrong_old), None);
        let mut same_build = fact(&record, "cat");
        same_build.restart.new_build = Some("a".into());
        assert_eq!(record.restored_change(&same_build), None);
    }

    // Given: a record whose session awaits the boundary's first request, not started and
    //        started, held by a live foreign core in one case
    // A started send does not resume without proof that the host saved its answer.
    // The owner's check comes first, even when the history proves the answer.
    #[test]
    fn a_session_that_awaits_its_first_request_is_never_resumed() {
        let v = versions();
        let conversation = &history()[..2];
        let awaiting = |sent: bool| crate::provider::claude_agent_sdk::intent::Awaiting {
            key: crate::provider::claude_agent_sdk::intent::IntentKey::of("ckpt", &[], &[]),
            tree: crate::provider::claude_agent_sdk::intent::TreeRecord::of(None),
            sent,
        };
        let record = |sent: bool| Binding {
            awaiting: Some(awaiting(sent)),
            host: HostPosition {
                messages: 0,
                fingerprint: fingerprint_of(&[]),
            },
            sdk: None,
            turns: 0,
            ..settled()
        };
        assert_eq!(
            cause(judge_plain(&record(true), conversation)),
            Cause::FirstRequestUnknown
        );
        assert_eq!(
            cause(judge_plain(&record(false), conversation)),
            Cause::AwaitingFirstRequest
        );
        let answered = Binding {
            awaiting: Some(awaiting(true)),
            ..settled()
        };
        assert_eq!(
            cause(judge_plain(&answered, &conversation[..1])),
            Cause::FirstRequestUnknown
        );
        assert!(judge_plain(&answered, conversation).is_ok());
        let alive = |pid: u32| pid == 77;
        let foreign = Binding {
            holder: 77,
            ..answered
        };
        assert_eq!(
            cause(judged(
                &foreign,
                &now(&v, &alive),
                conversation,
                None,
                Transcript::Found(confirmed())
            )),
            Cause::ForeignHolder
        );
        assert_eq!(
            record(false)
                .judge_awaiting("run-1", 10, &|_| false, &[])
                .unwrap(),
            Some(awaiting(false))
        );
        assert_eq!(
            settled()
                .judge_awaiting("run-1", 10, &|_| false, &[])
                .unwrap(),
            None
        );
        let refused = record(true)
            .judge_awaiting("run-1", 10, &|_| false, &[])
            .unwrap_err();
        assert_eq!(refused.cause, Cause::FirstRequestUnknown);
        let refused = foreign
            .judge_awaiting("run-1", 10, &alive, &[])
            .unwrap_err();
        assert_eq!(refused.cause, Cause::ForeignHolder);
        let other_run = Binding {
            run_id: "run-2".into(),
            ..record(false)
        };
        let refused = other_run
            .judge_awaiting("run-1", 10, &|_| false, &[])
            .unwrap_err();
        assert_eq!(
            refused.cause,
            Cause::OtherRun,
            "the request's run is checked"
        );
        let other_format = Binding {
            format: BINDING_FORMAT + 1,
            ..record(false)
        };
        let refused = other_format
            .judge_awaiting("run-1", 10, &|_| false, &[])
            .unwrap_err();
        assert_eq!(refused.cause, Cause::OtherFormat);
    }

    // Given: a run's directory with a transcript copy, scratch directories and temporary files,
    //        and each state a run can end in, one row at a time: no records; a plain finished
    //        record; a record that awaits a first request, not started and started; a boundary
    //        record with and without a session record; a record of a boundary session whose first
    //        first and its second turn; and a record that cannot be read
    // When: the run ends as a terminal run (it can be continued) and as a deleted one
    // Then: for each row the expected outcome is written out here: a boundary that is not
    //       finished keeps `binding.json` and `intent.json` byte for byte (what a restart would
    //       find, to be settled by the next request) and nothing else; a finished run, or none,
    //       leaves nothing; an unreadable record removes nothing and says so; a deletion leaves
    //       nothing in every row; ending again changes nothing
    #[test]
    fn a_terminal_run_keeps_the_records_of_an_unfinished_boundary_and_nothing_else() {
        use crate::provider::claude_agent_sdk::intent::{Awaiting, IntentKey, TreeRecord};
        let awaiting = |sent: bool| Awaiting {
            key: IntentKey::of("ckpt", &[], &[]),
            tree: TreeRecord::of(None),
            sent,
        };
        let boundary_session = |turns: u64| {
            let mut record = settled();
            record.turns = turns;
            record.transition = Some(Transition {
                boundary_id: "boundary-1".into(),
                method: Method::HostSummary,
                reasons: vec!["compaction".into()],
                old_build: None,
                new_build: None,
                old_catalog: None,
                new_catalog: None,
                old_catalog_digest: "cat".into(),
                new_catalog_digest: "cat".into(),
                session_id: "session-b".into(),
                host_messages: 0,
                sdk_entries: None,
                member: None,
                old_model: None,
                new_model: None,
                old_system_digest: None,
                new_system_digest: None,
                replaced: None,
                checkpoint: Some("ckpt".into()),
                finding: None,
            });
            record
        };
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Outcome {
            Gone,
            Kept,
            Unreadable,
        }
        const INTENT: &[u8] = b"{\"opaque\": \"never read by the end of a run\"}";
        type Row = (
            &'static str,
            Option<Binding>,
            bool,
            Option<&'static str>,
            Outcome,
        );
        let rows: Vec<Row> = vec![
            ("no records", None, false, None, Outcome::Gone),
            (
                "a finished record",
                Some(settled()),
                false,
                None,
                Outcome::Gone,
            ),
            (
                "awaiting, not started",
                Some(Binding {
                    awaiting: Some(awaiting(false)),
                    ..settled()
                }),
                false,
                None,
                Outcome::Kept,
            ),
            (
                "awaiting, started",
                Some(Binding {
                    awaiting: Some(awaiting(true)),
                    ..settled()
                }),
                false,
                None,
                Outcome::Kept,
            ),
            (
                "a boundary record beside the old session's record",
                Some(settled()),
                true,
                None,
                Outcome::Kept,
            ),
            ("a boundary record alone", None, true, None, Outcome::Kept),
            (
                "a boundary session whose first request was answered",
                Some(boundary_session(1)),
                false,
                None,
                Outcome::Gone,
            ),
            (
                "an unreadable record",
                None,
                false,
                Some("not json"),
                Outcome::Unreadable,
            ),
            (
                "an unreadable record beside a boundary record",
                None,
                true,
                Some("not json"),
                Outcome::Unreadable,
            ),
        ];
        let make = |record: Option<&Binding>, intent: bool, raw: Option<&str>| {
            let temp = tempfile::tempdir().unwrap();
            let dir = RunDir(temp.path().join("run"));
            std::fs::create_dir_all(dir.0.join("config/projects")).unwrap();
            std::fs::create_dir_all(dir.0.join("stage/session-b")).unwrap();
            std::fs::write(dir.0.join("config/projects/t.jsonl"), b"{}").unwrap();
            std::fs::write(dir.0.join("binding.json.tmp"), b"x").unwrap();
            std::fs::write(dir.0.join("intent.json.tmp"), b"x").unwrap();
            if let Some(record) = record {
                dir.write(record).unwrap();
            }
            if let Some(raw) = raw {
                std::fs::write(dir.0.join(BINDING_FILE), raw).unwrap();
            }
            if intent {
                std::fs::write(dir.0.join("intent.json"), INTENT).unwrap();
            }
            (temp, dir)
        };
        let names = |dir: &RunDir| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&dir.0)
                .map(|entries| {
                    entries
                        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        };
        let bytes = |dir: &RunDir, name: &str| std::fs::read(dir.0.join(name)).ok();
        for (name, record, intent, raw, expected) in rows {
            let (_temp, dir) = make(record.as_ref(), intent, raw);
            let (binding_before, intent_before) =
                (bytes(&dir, BINDING_FILE), bytes(&dir, "intent.json"));
            let before = names(&dir);
            let ended = dir.reclaim(End::Terminal);
            match expected {
                Outcome::Gone => {
                    ended.unwrap_or_else(|error| panic!("{name}: {error}"));
                    assert!(!dir.0.exists(), "{name}: nothing is left");
                }
                Outcome::Kept => {
                    ended.unwrap_or_else(|error| panic!("{name}: {error}"));
                    let mut wanted: Vec<String> = [
                        binding_before.as_ref().map(|_| BINDING_FILE),
                        intent_before.as_ref().map(|_| "intent.json"),
                    ]
                    .into_iter()
                    .flatten()
                    .map(str::to_owned)
                    .collect();
                    wanted.sort();
                    assert_eq!(
                        names(&dir),
                        wanted,
                        "{name}: the two records and nothing else"
                    );
                    assert_eq!(bytes(&dir, BINDING_FILE), binding_before, "{name}: binding");
                    assert_eq!(bytes(&dir, "intent.json"), intent_before, "{name}: intent");
                    dir.reclaim(End::Terminal).unwrap();
                    assert_eq!(bytes(&dir, BINDING_FILE), binding_before, "{name}: again");
                    assert_eq!(bytes(&dir, "intent.json"), intent_before, "{name}: again");
                }
                Outcome::Unreadable => {
                    assert!(ended.is_err(), "{name}: said so");
                    assert_eq!(names(&dir), before, "{name}: nothing was removed");
                    assert_eq!(bytes(&dir, BINDING_FILE), binding_before, "{name}: binding");
                }
            }
            dir.reclaim(End::Deleted).unwrap();
            assert!(!dir.0.exists(), "{name}: a deleted run leaves nothing");
            assert!(
                RunDir(dir.0.clone()).reclaim(End::Terminal).is_ok(),
                "{name}: gone is done"
            );
        }
    }

    // Given: a run's session record and the launch record beside it
    // When: a launch is marked, finished and judged, and a check marks over it
    // Then: the session record is byte for byte what it was and its token is unchanged: nothing
    //       that compares the record (a restored session's change detection) sees the launch record
    #[test]
    fn a_launch_record_beside_the_session_record_changes_neither() {
        use crate::provider::claude_agent_sdk::stop;
        let temp = tempfile::tempdir().unwrap();
        let dir = RunDir(temp.path().join("run"));
        std::fs::create_dir_all(&dir.0).unwrap();
        let binding = settled();
        dir.write_durable(&binding).unwrap();
        let bytes = std::fs::read(dir.0.join(BINDING_FILE)).unwrap();
        let token = dir.read().unwrap().unwrap().token();
        assert_eq!(token, binding.token());
        // A loadable session record that names no holder (holder 0, as an older build leaves it)
        // is not evidence of anything: only the launch record is read.
        assert_eq!(binding.holder, 0);
        let alone = stop::judge(&dir, "run-1", &crate::provider::claude_agent_sdk::HostProc);
        assert_eq!(alone.unwrap_err().cause(), stop::StopCause::NotRecorded);
        let ticket = stop::mark(&dir, "run-1").unwrap();
        let _ = stop::judge(&dir, "run-1", &crate::provider::claude_agent_sdk::HostProc);
        stop::finish(ticket, None);
        let _ = stop::judge(&dir, "run-1", &crate::provider::claude_agent_sdk::HostProc);
        assert_eq!(std::fs::read(dir.0.join(BINDING_FILE)).unwrap(), bytes);
        assert_eq!(dir.read().unwrap().unwrap().token(), token);
    }

    // Given: a run whose boundary is unfinished (a boundary record exists) and a `launch.json` of
    //        each kind: a regular file, a directory with content, a link to a file outside the
    //        run, and a tmp file of a launch record
    // When: the run ends as a terminal run
    // Then: only a regular `launch.json` stays, byte for byte, beside the boundary record; a
    //       directory of that name goes with its content, a link goes and its target is not
    //       touched, a tmp file goes; a run with no boundary keeps a regular `launch.json` alone and
    //       nothing else, and a deleted run leaves nothing whatever the file is
    #[test]
    fn a_terminal_run_keeps_its_launch_record_as_a_regular_file_only() {
        use std::os::unix::fs::symlink;
        const LAUNCH: &[u8] = b"{\"kept\": \"as it is\"}";
        let launch = super::super::stop::LAUNCH_FILE;
        let make = |kind: &str, boundary: bool| {
            let temp = tempfile::tempdir().unwrap();
            let dir = RunDir(temp.path().join("run"));
            std::fs::create_dir_all(dir.0.join("config/projects")).unwrap();
            std::fs::write(dir.0.join("config/projects/t.jsonl"), b"{}").unwrap();
            std::fs::write(dir.0.join(format!("{launch}.0123.0.tmp")), b"x").unwrap();
            if boundary {
                std::fs::write(dir.0.join("intent.json"), b"{}").unwrap();
            }
            let outside = temp.path().join("outside.json");
            std::fs::write(&outside, LAUNCH).unwrap();
            match kind {
                "file" => std::fs::write(dir.0.join(launch), LAUNCH).unwrap(),
                "directory" => {
                    std::fs::create_dir_all(dir.0.join(launch)).unwrap();
                    std::fs::write(dir.0.join(launch).join("inner"), b"x").unwrap();
                }
                "link" => symlink(&outside, dir.0.join(launch)).unwrap(),
                other => panic!("{other}"),
            }
            (temp, dir, outside)
        };
        let names = |dir: &RunDir| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&dir.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        for kind in ["file", "directory", "link"] {
            let (_temp, dir, outside) = make(kind, true);
            dir.reclaim(End::Terminal).unwrap();
            let mut wanted = vec!["intent.json".to_owned()];
            if kind == "file" {
                wanted.push(launch.to_owned());
            }
            wanted.sort();
            assert_eq!(names(&dir), wanted, "{kind}: what stays");
            if kind == "file" {
                assert_eq!(std::fs::read(dir.0.join(launch)).unwrap(), LAUNCH);
            }
            assert_eq!(
                std::fs::read(&outside).unwrap(),
                LAUNCH,
                "{kind}: a link's target"
            );
            dir.reclaim(End::Terminal).unwrap();
            assert_eq!(names(&dir), wanted, "{kind}: ending again changes nothing");

            // No boundary record: a finished run is continued in place on the evidence of its
            // last tree's stop, so a regular launch record alone stays and nothing else does.
            let (_temp, dir, outside) = make(kind, false);
            dir.reclaim(End::Terminal).unwrap();
            if kind == "file" {
                assert_eq!(
                    names(&dir),
                    [launch.to_owned()],
                    "{kind}: only the launch record"
                );
                assert_eq!(std::fs::read(dir.0.join(launch)).unwrap(), LAUNCH);
            } else {
                assert!(
                    !dir.0.exists(),
                    "{kind}: without a boundary or a regular launch record nothing is left"
                );
            }
            assert_eq!(
                std::fs::read(&outside).unwrap(),
                LAUNCH,
                "{kind}: a link's target"
            );
            let (_temp, dir, _) = make(kind, false);
            dir.reclaim(End::Deleted).unwrap();
            assert!(!dir.0.exists(), "{kind}: a deleted run leaves nothing");
        }
    }

    // Given: a run directory that is itself a link to a directory outside the run, whose content
    //        looks like a run's (records, a launch record, a directory)
    // When: the run ends as a terminal run (with and without a boundary record there) or is deleted
    // Then: only the link is removed; the target and everything in it stay byte for byte
    #[test]
    fn ending_a_run_whose_directory_is_a_link_removes_the_link_only() {
        use std::os::unix::fs::symlink;
        let launch = super::super::stop::LAUNCH_FILE;
        for (end, name) in [
            (End::Terminal, "terminal"),
            (End::Terminal, "terminal-with-boundary"),
            (End::Deleted, "deleted"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let target = temp.path().join("elsewhere");
            std::fs::create_dir_all(target.join("config/projects")).unwrap();
            std::fs::write(target.join("config/projects/t.jsonl"), b"{}").unwrap();
            std::fs::write(target.join(launch), b"launch").unwrap();
            std::fs::write(target.join("notes.txt"), b"not the run's").unwrap();
            if name == "terminal-with-boundary" {
                std::fs::write(target.join("intent.json"), b"{}").unwrap();
            }
            let snapshot = |root: &Path| -> Vec<(String, Option<Vec<u8>>)> {
                let mut all = Vec::new();
                let mut stack = vec![root.to_owned()];
                while let Some(dir) = stack.pop() {
                    for entry in std::fs::read_dir(&dir).unwrap() {
                        let path = entry.unwrap().path();
                        let shown = path.strip_prefix(root).unwrap().display().to_string();
                        if path.is_dir() {
                            stack.push(path);
                            all.push((shown, None));
                        } else {
                            all.push((shown, Some(std::fs::read(&path).unwrap())));
                        }
                    }
                }
                all.sort();
                all
            };
            let before = snapshot(&target);
            let dir = RunDir(temp.path().join("run"));
            symlink(&target, &dir.0).unwrap();
            dir.reclaim(end).unwrap();
            assert!(
                std::fs::symlink_metadata(&dir.0).is_err(),
                "{name}: the link is gone"
            );
            assert_eq!(snapshot(&target), before, "{name}: the target is untouched");
            dir.reclaim(end).unwrap();
        }
    }

    // Given: a run directory and a dedicated profile store beside it (never inside it)
    // When: the run is ended, both ways (a terminal run without a record, a deleted thread)
    // Then: the run's directory is gone and the profile's credential file is byte-identical
    #[test]
    fn ending_a_run_never_reaches_the_profile_beside_it() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir(&profile).unwrap();
        std::fs::write(profile.join(".credentials.json"), "synthetic-credential").unwrap();
        for (end, name) in [(End::Terminal, "terminal"), (End::Deleted, "deleted")] {
            let run = RunDir(temp.path().join(name));
            std::fs::create_dir_all(run.0.join("config")).unwrap();
            std::fs::write(run.0.join("config").join(".claude.json"), "{}").unwrap();
            run.reclaim(end).unwrap();
            assert!(!run.0.exists(), "{name}: the run is gone");
            assert_eq!(
                std::fs::read(profile.join(".credentials.json")).unwrap(),
                b"synthetic-credential",
                "{name}: the profile is untouched"
            );
        }
    }

    // Given: a record the host history has fallen behind, and one it no longer matches
    // When: each is judged
    // Then: each is its own cause
    #[test]
    fn a_record_that_disagrees_with_the_host_is_refused_either_way() {
        let b = settled();
        assert_eq!(
            cause(judge_plain(&b, &history()[..1])),
            Cause::HostBehindRecord
        );
        let mut rewritten = history()[..3].to_vec();
        rewritten[1] = text(Role::Assistant, "edited");
        assert_eq!(
            cause(judge_plain(&b, &rewritten)),
            Cause::HostHistoryChanged
        );
    }

    // Given: a record saved at the step that called two tools, and a host that has since
    // answered both calls, in the order of the batch, with user input beside the results
    // When: it is judged, with and without another declared seal
    // Then: it is the completed-batch candidate (U3), and a sealed wait is something else
    #[test]
    fn a_completed_batch_the_session_never_received_is_a_candidate_of_its_own() {
        let refusal = judge_plain(&open(), &history()).unwrap_err();
        assert_eq!(refusal.cause, candidate_of(Reason::CompletedBatch));
        assert_eq!(refusal.finding(), Some(Finding::CompletedBatch));
        assert!(
            refusal.reason.starts_with("Start a new run or thread")
                && refusal.reason.contains("finished on the host")
                && refusal.recovery.contains("host summary"),
            "{refusal}"
        );
        // The runtime cuts a terminal reason at 500 characters, behind a wrapper of about 150: the
        // refusal stays short however many calls the batch had, and what to do comes first.
        let mut many = open();
        many.pending = (0..40).map(|n| format!("toolu_{n:0>30}")).collect();
        assert!(refusal.to_string().chars().count() <= 280, "{refusal}");
        let batch_fault = many.batch_fault(BatchFault::NotLastBatch);
        assert!(
            batch_fault.to_string().chars().count() <= 330,
            "{batch_fault}"
        );
        assert!(batch_fault.reason.contains("and 39 more"));
        // User input that came with the results (and later turns of the user) is allowed.
        let mut with_input = history();
        with_input[5].content.push(ContentBlock::Text {
            text: "and also".into(),
        });
        with_input.push(text(Role::User, "later"));
        assert_eq!(
            cause(judge_plain(&open(), &with_input)),
            candidate_of(Reason::CompletedBatch)
        );
        // A catalog difference beside it is recorded, not hidden.
        let mut catalog = open();
        catalog.catalog_digest = "other".into();
        assert_eq!(
            cause(judge_plain(&catalog, &history())),
            Cause::Candidate(Candidate {
                reason: Reason::CompletedBatch,
                catalog_changed: true,
            })
        );
    }

    // Given: the stopped session of a sealed wait whose results the host holds, beside a tool
    //        catalog that differs, a seal whose results the host still holds open, and another
    //        difference as well
    // When: each is asked whether a restart's summary replaces it
    // Then: the seal alone is, the seal beside a differing catalog is only when the same restart
    //       proves the catalog, and a seal not yet confirmed, or any other difference beside it,
    //       never is
    #[test]
    fn a_sealed_wait_beside_a_catalog_change_is_replaced_only_when_the_restart_proves_it() {
        let seal = vec!["call-2".to_owned()];
        let v = versions();
        let alive = |_: u32| false;
        let refusal = |binding: &Binding, conversation: &[Message]| {
            judged(
                binding,
                &now(&v, &alive),
                conversation,
                Some(&seal),
                Transcript::Missing,
            )
            .expect_err("refused")
        };
        let plain = refusal(&open(), &history());
        assert_eq!(
            plain.cause,
            Cause::SealedWait {
                results_confirmed: true
            }
        );
        assert!(plain.is_confirmed_sealed_wait(false) && plain.is_confirmed_sealed_wait(true));

        let mut changed = open();
        changed.catalog_digest = "other".into();
        let beside = refusal(&changed, &history());
        assert_eq!(
            beside.cause,
            Cause::Composite(vec![
                Cause::CatalogChanged,
                Cause::SealedWait {
                    results_confirmed: true
                }
            ])
        );
        assert!(beside.is_confirmed_sealed_wait(true));
        assert!(!beside.is_confirmed_sealed_wait(false));

        let unconfirmed = refusal(&changed, &history()[..4]);
        assert!(
            !unconfirmed.is_confirmed_sealed_wait(true),
            "{unconfirmed:?}"
        );

        let mut settings = changed.clone();
        settings.model = "another-model".into();
        let more = refusal(&settings, &history());
        assert!(!more.is_confirmed_sealed_wait(true), "{more:?}");

        let mut account = changed;
        account.account = "another-account".into();
        let more = refusal(&account, &history());
        assert!(!more.is_confirmed_sealed_wait(true), "{more:?}");
    }

    // Given: the states that look like a completed batch but are not one
    // When: each is judged
    // Then: each is its own cause (a sealed wait, an outcome the host does not know, a batch the
    // host's results do not answer), and none is the completed-batch candidate
    #[test]
    fn what_looks_like_a_completed_batch_but_is_not_is_never_the_candidate() {
        let seal = vec!["call-2".to_owned()];
        let v = versions();
        let alive = |_: u32| false;
        let with_seal = |conversation: &[Message], seal: Option<&[String]>| {
            cause(judged(
                &open(),
                &now(&v, &alive),
                conversation,
                seal,
                Transcript::Missing,
            ))
        };
        // Sealed on a wait the host still holds open, and after the host confirmed its results.
        assert_eq!(
            with_seal(&history()[..4], Some(&seal)),
            Cause::SealedWait {
                results_confirmed: false
            }
        );
        assert_eq!(
            with_seal(&history(), Some(&seal)),
            Cause::SealedWait {
                results_confirmed: true
            }
        );
        // A seal naming a call that is not in the batch says nothing about this batch.
        let foreign_seal = vec!["call-9".to_owned()];
        assert_eq!(
            with_seal(&history()[..4], Some(&foreign_seal)),
            Cause::OutcomeUnknown
        );
        assert_eq!(
            with_seal(&history(), Some(&foreign_seal)),
            candidate_of(Reason::CompletedBatch)
        );
        // No result at all, and only some of them.
        assert_eq!(with_seal(&history()[..4], None), Cause::OutcomeUnknown);
        let mut partial = history();
        partial.pop();
        assert_eq!(with_seal(&partial, None), Cause::OutcomeUnknown);
        // A record that confirms an SDK position beside unanswered calls is inconsistent.
        let mut positioned = open();
        positioned.sdk = Some(confirmed());
        assert_eq!(
            cause(judge_plain(&positioned, &history())),
            Cause::BatchMismatch(BatchFault::SdkPositionWithPending)
        );
        // The host committed a summary of the batch and the session never took it over: what the
        // host now sends starts from its checkpoint, so the record's batch is not asked about.
        let calls = open().pending;
        let mut rewritten = history();
        rewritten[0] = text(Role::User, "[COMPACTION CHECKPOINT]");
        for (conversation, expected) in [
            (
                vec![text(Role::User, "[COMPACTION CHECKPOINT]")],
                Cause::Composite(vec![Cause::OutcomeUnknown, Cause::HostBehindRecord]),
            ),
            (
                rewritten,
                Cause::Composite(vec![Cause::OutcomeUnknown, Cause::HostHistoryChanged]),
            ),
        ] {
            let refusal = judge_plain(&open(), &conversation).expect_err("refused");
            assert_eq!(refusal.cause, expected);
            assert_eq!(refusal.completed_batch_finding(&calls, &calls, true), None);
        }
    }

    // Given: a completed batch, and each one change that makes the host's record not the answer to
    // the batch the record names
    // When: each is judged
    // Then: each fails for its own reason and no other, and the unchanged control is the candidate
    #[test]
    fn each_way_the_results_miss_the_batch_is_refused_for_that_reason_alone() {
        let control = judge_plain(&open(), &history()).unwrap_err().cause;
        assert_eq!(control, candidate_of(Reason::CompletedBatch));
        let fault = |conversation: Vec<Message>, binding: &Binding| {
            cause(judge_plain(binding, &conversation))
        };
        let batch_fault = Cause::BatchMismatch;

        let mut reordered = history();
        reordered.swap(4, 5);
        assert_eq!(
            fault(reordered, &open()),
            batch_fault(BatchFault::ResultsReordered)
        );

        let mut foreign = history();
        foreign[5] = user(vec![result("call-9")]);
        assert_eq!(
            fault(foreign, &open()),
            batch_fault(BatchFault::ResultsForeign)
        );

        let mut twice = history();
        twice[5] = user(vec![result("call-1")]);
        assert_eq!(
            fault(twice, &open()),
            batch_fault(BatchFault::ResultsDuplicated)
        );

        let mut between = history();
        between.insert(5, text(Role::User, "between"));
        assert_eq!(
            fault(between, &open()),
            batch_fault(BatchFault::ResultsNotAdjacent)
        );

        let mut inside = history_in_one_message();
        inside[4].content.insert(
            1,
            ContentBlock::Text {
                text: "between".into(),
            },
        );
        assert_eq!(
            fault(inside, &open()),
            batch_fault(BatchFault::ResultsNotAdjacent)
        );

        let mut empty = history();
        empty[5] = user(vec![ContentBlock::ToolResult {
            tool_call_id: "call-2".into(),
            content: Vec::new(),
            is_error: false,
        }]);
        assert_eq!(fault(empty, &open()), batch_fault(BatchFault::ResultEmpty));

        let mut by_assistant = history();
        by_assistant.push(text(Role::Assistant, "the host went on"));
        assert_eq!(
            fault(by_assistant, &open()),
            batch_fault(BatchFault::NotUserInput)
        );

        let mut other_order = open();
        other_order.pending = vec!["call-2".into(), "call-1".into()];
        assert_eq!(
            fault(history(), &other_order),
            batch_fault(BatchFault::NotLastBatch)
        );
        let mut fewer = open();
        fewer.pending = vec!["call-1".into()];
        assert_eq!(
            fault(history(), &fewer),
            batch_fault(BatchFault::NotLastBatch)
        );
        let mut renamed = open();
        renamed.pending = vec!["call-1".into(), "call-9".into()];
        assert_eq!(
            fault(history(), &renamed),
            batch_fault(BatchFault::NotLastBatch)
        );
        let mut not_a_batch = open();
        not_a_batch.host.messages = 2;
        not_a_batch.host.fingerprint = fingerprint_of(&history()[..2]);
        assert_eq!(
            fault(history(), &not_a_batch),
            batch_fault(BatchFault::NotLastBatch)
        );
    }

    // Given: a completed batch whose calls were changed on the host under the same IDs, and one
    // whose history was rewritten before it
    // When: each is judged
    // Then: the host history no longer matches the record, so the batch is not the original one and
    // the case is no candidate
    #[test]
    fn a_batch_altered_under_the_same_ids_is_not_the_original_batch() {
        let mut changed = history();
        changed[3].content[0] = call("call-1", "elsewhere");
        let refusal = judge_plain(&open(), &changed).unwrap_err();
        assert!(
            matches!(&refusal.cause, Cause::Composite(causes)
                if causes.contains(&Cause::HostHistoryChanged)),
            "{refusal:?}"
        );
        assert_eq!(refusal.finding(), None);
        let mut earlier = history();
        earlier[0] = text(Role::User, "another question");
        assert!(
            !judge_plain(&open(), &earlier)
                .unwrap_err()
                .cause
                .is_candidate()
        );
    }

    // Given: the answers to a completed batch in each form the host records them (one message per
    // call, as the runtime does, and all in one), with an error result, and with the body or the
    // error flag of a result changed
    // When: each is judged
    // Then: every form is the completed-batch candidate; a result that finished with an error is
    // one too. (The body and the flag are the host's own record: they are held to being present,
    // not compared with anything else.)
    #[test]
    fn the_answers_of_a_completed_batch_are_accepted_in_each_form_the_host_records() {
        let batch = candidate_of(Reason::CompletedBatch);
        assert_eq!(cause(judge_plain(&open(), &history())), batch);
        assert_eq!(
            cause(judge_plain(&open(), &history_in_one_message())),
            batch
        );
        let mut failed = history();
        failed[4] = user(vec![ContentBlock::ToolResult {
            tool_call_id: "call-1".into(),
            content: vec![ToolResultContent::Text {
                text: "no such file".into(),
            }],
            is_error: true,
        }]);
        assert_eq!(cause(judge_plain(&open(), &failed)), batch);
        let mut other_body = history();
        other_body[5] = user(vec![ContentBlock::ToolResult {
            tool_call_id: "call-2".into(),
            content: vec![ToolResultContent::Text {
                text: "another body".into(),
            }],
            is_error: false,
        }]);
        assert_eq!(cause(judge_plain(&open(), &other_body)), batch);
    }

    // Given: a record that is a candidate on its own (a copy that is missing, another writer's
    // version, a completed batch), and the same with a host tail the session did not produce
    // When: each is judged
    // Then: the tail is a difference of its own, so the case is a composite and no candidate; the
    // candidate alone stays one
    #[test]
    fn an_untrusted_tail_is_not_hidden_behind_a_candidate() {
        let alive = |_: u32| false;
        let other_writer = Versions {
            claude_code: "9".into(),
            ..versions()
        };
        let mut with_tail = history()[..2].to_vec();
        with_tail.push(text(Role::Assistant, "said by another profile"));
        let judge_with = |v: &Versions, conversation: &[Message], transcript: Transcript| {
            judged(&settled(), &now(v, &alive), conversation, None, transcript)
                .unwrap_err()
                .cause
        };
        for (v, transcript) in [
            (versions(), Transcript::Missing),
            (other_writer.clone(), Transcript::Found(confirmed())),
        ] {
            assert!(
                matches!(
                    judge_with(&v, &with_tail, transcript.clone()),
                    Cause::Composite(causes) if causes.contains(&Cause::UntrustedTail)
                ),
                "{transcript:?}"
            );
            let mut plain = history()[..2].to_vec();
            plain.push(text(Role::User, "a plain new input"));
            assert!(judge_with(&v, &plain, transcript).is_candidate());
        }
        // Alone, with a sound copy, it is the T4 refusal and no candidate.
        assert_eq!(
            judge_with(&versions(), &with_tail, Transcript::Found(confirmed())),
            Cause::UntrustedTail
        );
    }

    // Given: the copy's projects entry is a file, not a directory, and a stray file among the
    // project directories
    // When: the copy is read
    // Then: the first is an unreadable copy and no missing one; the second is skipped
    #[test]
    fn a_projects_entry_that_is_not_a_directory_is_not_a_missing_copy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("projects"), b"not a directory").unwrap();
        assert!(matches!(
            read_transcript(dir.path(), "s"),
            Transcript::Unreadable(_)
        ));
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(other.path().join("projects")).unwrap();
        std::fs::write(other.path().join("projects").join("stray"), b"x").unwrap();
        assert_eq!(read_transcript(other.path(), "s"), Transcript::Missing);
    }

    // Given: a turn with a thinking block, and copies that change only its signature, only its
    // text, and only a redacted block's payload
    // When: each is compared to the intact position
    // Then: a signature or a redacted payload alone is the opaque mismatch; the visible text
    // alone is an altered entry
    #[test]
    fn an_opaque_block_is_told_apart_by_its_signature_and_payload() {
        let signed = |signature: &str, thinking: &str| {
            format!(
                r#"{{"type":"assistant","uuid":"a2","message":{{"id":"msg_2","role":"assistant","content":[{{"type":"thinking","thinking":"{thinking}","signature":"{signature}"}}]}}}}"#
            )
        };
        let answer = r#"{"type":"assistant","uuid":"a3","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"answer"}]}}"#;
        let position = |lines: &[&str]| position_of(&transcript(lines)).unwrap();
        let intact = position(&[USER_1, ASSISTANT_1, &signed("sig-a", "mm"), answer]);
        assert_eq!(
            mismatch(
                &position(&[USER_1, ASSISTANT_1, &signed("sig-b", "mm"), answer]),
                &intact
            ),
            Cause::OpaqueMismatch
        );
        assert_eq!(
            mismatch(
                &position(&[
                    USER_1,
                    ASSISTANT_1,
                    &signed("sig-a", "mm"),
                    &answer.replace("answer", "ANSWER")
                ]),
                &intact
            ),
            Cause::ContentAltered
        );
        let redacted = |data: &str| {
            format!(
                r#"{{"type":"assistant","uuid":"a2","message":{{"id":"msg_2","role":"assistant","content":[{{"type":"redacted_thinking","data":"{data}"}}]}}}}"#
            )
        };
        let intact = position(&[USER_1, ASSISTANT_1, &redacted("blob-a"), answer]);
        assert_eq!(
            mismatch(
                &position(&[USER_1, ASSISTANT_1, &redacted("blob-b"), answer]),
                &intact
            ),
            Cause::OpaqueMismatch
        );
    }

    #[test]
    fn a_record_without_a_confirmed_position_is_never_resumed() {
        let mut b = settled();
        b.sdk = None;
        assert!(
            judge_plain(&b, &history()[..2])
                .unwrap_err()
                .reason
                .contains("no confirmed SDK position")
        );
    }

    fn transcript(lines: &[&str]) -> String {
        lines.join("\n")
    }

    const USER_1: &str =
        r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"hello"}}"#;
    const ASSISTANT_1: &str = r#"{"type":"assistant","uuid":"a1","message":{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"hi"}]}}"#;
    const NOISE: &str = r#"{"type":"queue-operation","operation":"enqueue"}"#;

    #[test]
    fn a_message_split_over_lines_counts_once_and_bookkeeping_is_not_the_conversation() {
        let split = r#"{"type":"assistant","uuid":"a2","message":{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"more"}]}}"#;
        let found = position_of(&transcript(&[USER_1, NOISE, ASSISTANT_1, split])).unwrap();
        assert_eq!(found.assistant_messages, 1);
        assert_eq!(found.last_assistant_id.as_deref(), Some("msg_1"));
        let without_noise = position_of(&transcript(&[USER_1, ASSISTANT_1, split])).unwrap();
        assert_eq!(found, without_noise);
    }

    #[test]
    fn a_missing_altered_appended_or_damaged_entry_changes_what_is_found() {
        let whole = position_of(&transcript(&[USER_1, ASSISTANT_1])).unwrap();
        let altered = ASSISTANT_1.replace("\"hi\"", "\"bye\"");
        let appended = r#"{"type":"user","uuid":"u2","message":{"role":"user","content":"more"}}"#;
        for other in [
            transcript(&[USER_1]),
            transcript(&[USER_1, &altered]),
            transcript(&[USER_1, ASSISTANT_1, appended]),
            transcript(&[ASSISTANT_1, USER_1]),
        ] {
            assert_ne!(position_of(&other).unwrap(), whole, "{other}");
        }
        let truncated = &ASSISTANT_1[..ASSISTANT_1.len() - 9];
        let error = position_of(&transcript(&[USER_1, truncated])).unwrap_err();
        assert!(error.contains("line 2"), "{error}");
        assert!(position_of(&transcript(&[r#"{"type":"assistant","uuid":"x"}"#])).is_err());
    }

    // Given: a run directory with no record, one with a record, and one whose record entry is a
    //        link that points nowhere
    // When: each is asked whether it holds a record
    // Then: only the first holds none; the broken link is still the record's entry
    #[test]
    fn a_dangling_link_is_still_the_runs_session_record() {
        let dir = tempfile::tempdir().unwrap();
        let run = RunDir(dir.path().to_owned());
        assert!(!run.has_record().unwrap());
        std::os::unix::fs::symlink(dir.path().join("nowhere"), dir.path().join(BINDING_FILE))
            .unwrap();
        assert!(run.has_record().unwrap(), "a dangling link is an entry");
        std::fs::remove_file(dir.path().join(BINDING_FILE)).unwrap();
        std::fs::write(dir.path().join(BINDING_FILE), b"{}").unwrap();
        assert!(run.has_record().unwrap());
    }

    fn copy_with(lines: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("-work");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("s.jsonl"), lines.join("\n")).unwrap();
        dir
    }

    const ASSISTANT_2_TEXT: &str = r#"{"type":"assistant","uuid":"a2","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"first block"}]}}"#;
    const ASSISTANT_2_MORE: &str = r#"{"type":"assistant","uuid":"a3","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"second block"}]}}"#;
    const USER_2: &str =
        r#"{"type":"user","uuid":"u2","message":{"role":"user","content":"again"}}"#;

    fn reported_blocks() -> Vec<String> {
        ["first block", "second block"]
            .iter()
            .map(|text| {
                super::super::convert::block_key(&serde_json::json!({"type":"text","text":text}))
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn a_position_is_confirmed_only_when_the_copy_holds_the_whole_response() {
        let whole = copy_with(&[
            USER_1,
            ASSISTANT_1,
            USER_2,
            ASSISTANT_2_TEXT,
            ASSISTANT_2_MORE,
        ]);
        let found = confirmed_position(whole.path(), "s", "msg_2", &reported_blocks()).unwrap();
        assert_eq!(found.last_assistant_id.as_deref(), Some("msg_2"));
        assert_eq!(found.assistant_messages, 2);
        // Syntactically sound, the same ID, but the last block line has not been written.
        let missing_last = copy_with(&[USER_1, ASSISTANT_1, USER_2, ASSISTANT_2_TEXT]);
        let why =
            confirmed_position(missing_last.path(), "s", "msg_2", &reported_blocks()).unwrap_err();
        assert!(why.contains("1 of the 2 blocks"), "{why}");
        // The copy of the step before.
        let previous = copy_with(&[USER_1, ASSISTANT_1]);
        let why =
            confirmed_position(previous.path(), "s", "msg_2", &reported_blocks()).unwrap_err();
        assert!(why.contains("msg_1"), "{why}");
        // An empty copy, and one without any assistant entry.
        for lines in [&[][..], &[USER_1][..]] {
            let copy = copy_with(lines);
            assert!(confirmed_position(copy.path(), "s", "msg_2", &reported_blocks()).is_err());
        }
        // A line cut in the middle.
        let cut = &ASSISTANT_2_MORE[..ASSISTANT_2_MORE.len() - 9];
        let torn = copy_with(&[USER_1, ASSISTANT_1, USER_2, ASSISTANT_2_TEXT, cut]);
        assert!(confirmed_position(torn.path(), "s", "msg_2", &reported_blocks()).is_err());
        // No copy at all.
        let nothing = tempfile::tempdir().unwrap();
        assert!(confirmed_position(nothing.path(), "s", "msg_2", &reported_blocks()).is_err());
    }

    #[test]
    fn an_opaque_block_of_the_response_must_be_in_the_copy_too() {
        const OPAQUE: &str = r#"{"type":"assistant","uuid":"a2","message":{"id":"msg_2","role":"assistant","content":[{"type":"redacted_thinking","data":"opaque-payload"}]}}"#;
        const TEXT: &str = r#"{"type":"assistant","uuid":"a3","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"the answer"}]}}"#;
        let reported: Vec<String> = [
            serde_json::json!({"type":"redacted_thinking","data":"opaque-payload"}),
            serde_json::json!({"type":"text","text":"the answer"}),
        ]
        .iter()
        .map(|block| super::super::convert::block_key(block).unwrap())
        .collect();
        let whole = copy_with(&[USER_1, ASSISTANT_1, USER_2, OPAQUE, TEXT]);
        assert!(confirmed_position(whole.path(), "s", "msg_2", &reported).is_ok());
        // Valid JSONL, the right ID, the visible block present: only the opaque line is missing.
        let without = copy_with(&[USER_1, ASSISTANT_1, USER_2, TEXT]);
        let why = confirmed_position(without.path(), "s", "msg_2", &reported).unwrap_err();
        assert!(why.contains("1 of the 2 blocks"), "{why}");
        // The payload is part of the match.
        let other = copy_with(&[
            USER_1,
            ASSISTANT_1,
            USER_2,
            &OPAQUE.replace("opaque-payload", "another"),
            TEXT,
        ]);
        assert!(confirmed_position(other.path(), "s", "msg_2", &reported).is_err());
    }

    #[test]
    fn the_diagnosis_of_a_damaged_record_cannot_panic_on_any_digest() {
        assert_eq!(short("abc"), "abc");
        assert_eq!(short("0123456789abcdef"), "0123456789ab");
        // Eleven ASCII characters and a multi-byte one: byte 12 is inside it.
        assert_eq!(short("0123456789aあ"), "0123456789aあ");
    }

    #[test]
    fn the_host_fingerprint_covers_content_not_only_ids() {
        let a = vec!["m1".to_owned(), "m2".to_owned()];
        let b = vec!["m1".to_owned(), "m2-edited".to_owned()];
        assert_ne!(fingerprint(&a), fingerprint(&b));
    }

    #[test]
    fn the_record_round_trips_and_a_broken_one_refuses_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let run = RunDir(dir.path().join("a"));
        std::fs::create_dir_all(&run.0).unwrap();
        assert_eq!(run.read().unwrap(), None);
        run.write(&settled()).unwrap();
        assert_eq!(run.read().unwrap(), Some(settled()));
        std::fs::write(run.0.join(BINDING_FILE), b"{ not json").unwrap();
        assert!(run.read().unwrap_err().reason.contains("cannot be parsed"));
        let other = RunDir(dir.path().join("b"));
        std::fs::create_dir_all(&other.0).unwrap();
        other.write(&settled()).unwrap();
        assert!(other.read().unwrap().is_some());
        run.remove().unwrap();
        run.remove().unwrap();
        assert!(!run.exists());
    }

    /// The request of the next member: its own model, instructions, output limit and effort.
    fn member_now<'a>(v: &'a Versions, alive: &'a (dyn Fn(u32) -> bool + Sync)) -> Current<'a> {
        Current {
            model: "n",
            system_digest: "sys-2",
            max_output_tokens: Some(128),
            effort: Some("high"),
            ..now(v, alive)
        }
    }

    fn judged_as_member(
        binding: &Binding,
        now: &Current<'_>,
        member_switch: bool,
        conversation: &[Message],
        transcript: Transcript,
    ) -> Result<Resume, Refusal> {
        let refs: Vec<&Message> = conversation.iter().collect();
        binding.judge(
            now,
            &Evidence {
                conversation: &refs,
                seal: None,
                catalog_change: None,
                member_switch,
            },
            || transcript,
        )
    }

    // Given: a record of a completed turn and a request for the next role-chain member, whose
    // model, instructions, output limit and effort all differ
    // When: it is judged with and without the boundary's member switch, and beside anything
    // else that differs or is unconfirmed
    // Then: with the member switch and a copy that is the confirmed one, it resumes as the new
    // member under the current instructions; without it, with another difference, with a copy
    // that is not the confirmed one or with an open batch, it is refused for that reason
    #[test]
    fn a_member_switch_explains_the_members_own_settings_and_nothing_else() {
        let alive = |_: u32| false;
        let v = versions();
        let conversation = history()[..2].to_vec();
        let member = member_now(&v, &alive);
        let found = || Transcript::Found(confirmed());
        assert_eq!(
            judged_as_member(&settled(), &member, true, &conversation, found()),
            Ok(Resume {
                earlier_protocol: None,
                catalog_changed: false,
                current_system: true,
                member_changed: true
            })
        );
        assert_eq!(
            judged_as_member(&settled(), &member, false, &conversation, found())
                .unwrap_err()
                .cause,
            Cause::SettingsChanged
        );
        // Nothing differs: the member fact carries nothing and the saved prompt is kept.
        assert_eq!(
            judged_as_member(&settled(), &now(&v, &alive), true, &conversation, found()),
            Ok(Resume {
                earlier_protocol: None,
                catalog_changed: false,
                current_system: false,
                member_changed: false
            })
        );
        // The copy is still held to the confirmed position.
        let mut altered = confirmed();
        altered.fingerprint = "other-fp".into();
        assert_eq!(
            judged_as_member(
                &settled(),
                &member,
                true,
                &conversation,
                Transcript::Found(altered)
            )
            .unwrap_err()
            .cause,
            Cause::ContentAltered
        );
        assert_eq!(
            judged_as_member(
                &settled(),
                &member,
                true,
                &conversation,
                Transcript::Missing
            )
            .unwrap_err()
            .cause,
            candidate_of(Reason::CopyMissing)
        );
        // Another account, another catalog, or another host history is not the member's.
        let mut other_account = settled();
        other_account.account = "acct-b".into();
        assert_eq!(
            judged_as_member(&other_account, &member, true, &conversation, found())
                .unwrap_err()
                .cause,
            Cause::AccountChanged
        );
        let mut other_catalog = settled();
        other_catalog.catalog_digest = "other".into();
        assert_eq!(
            judged_as_member(&other_catalog, &member, true, &conversation, found())
                .unwrap_err()
                .cause,
            Cause::CatalogChanged
        );
        let rewritten = [text(Role::User, "another opening"), history()[1].clone()];
        assert!(
            judged_as_member(&settled(), &member, true, &rewritten, found()).is_err(),
            "a history the record never confirmed is refused"
        );
        // An open tool batch is not a completed turn: its calls stay with the host.
        let open_cause =
            judged_as_member(&open(), &member, true, &history()[..4], Transcript::Missing)
                .unwrap_err()
                .cause;
        assert_ne!(open_cause, Cause::SettingsChanged);
    }

    // Given: a record of a completed turn, a request for the next member whose catalog also
    // differs, and both a member fact and a restart's proof of the catalog change
    // When: it is judged
    // Then: it is refused for the catalog: a member switch changes the instructions and the
    // model only, so the one boundary never carries a tool change as well
    #[test]
    fn a_member_switch_does_not_carry_a_catalog_change_with_it() {
        let alive = |_: u32| false;
        let v = versions();
        let conversation = history()[..2].to_vec();
        let refs: Vec<&Message> = conversation.iter().collect();
        let member = member_now(&v, &alive);
        let mut other_catalog = settled();
        other_catalog.catalog_digest = "other".into();
        let refusal = other_catalog
            .judge(
                &member,
                &Evidence {
                    conversation: &refs,
                    seal: None,
                    catalog_change: Some(CatalogChange {
                        old: "other",
                        new: member.catalog_digest,
                    }),
                    member_switch: true,
                },
                || Transcript::Found(confirmed()),
            )
            .unwrap_err();
        assert_eq!(refusal.cause, Cause::CatalogChanged);
    }

    // Given: a record whose last transition moved the session to another member
    // When: it is judged again with unchanged settings, and when it is saved and read back
    // Then: the CLI is handed the current prompt again (the copy still holds the one it was
    // resumed away from); the member and what it changed survive a save, and a record without
    // those fields still reads
    #[test]
    fn a_later_resume_keeps_the_members_prompt_and_the_transition_is_recorded() {
        let mut moved = settled();
        moved.transition = Some(Transition {
            boundary_id: "b-2".into(),
            method: Method::ResumeNewMember,
            reasons: vec!["member".into()],
            old_build: None,
            new_build: None,
            old_catalog: None,
            new_catalog: None,
            old_catalog_digest: "cat".into(),
            new_catalog_digest: "cat".into(),
            session_id: "s".into(),
            host_messages: 2,
            sdk_entries: Some(4),
            member: Some("claude/opus".into()),
            old_model: Some("m".into()),
            new_model: Some("n".into()),
            old_system_digest: Some("sys".into()),
            new_system_digest: Some("sys-2".into()),
            replaced: None,
            checkpoint: None,
            finding: None,
        });
        let resume = judge_plain(&moved, &history()[..2]).unwrap();
        assert!(resume.current_system && !resume.member_changed && !resume.catalog_changed);
        let saved = serde_json::to_string(&moved).unwrap();
        assert_eq!(serde_json::from_str::<Binding>(&saved).unwrap(), moved);
        assert!(saved.contains("resume_new_member") && saved.contains("claude/opus"));
        let mut record: serde_json::Value = serde_json::from_str(&saved).unwrap();
        let transition = record["transition"].as_object_mut().unwrap();
        for field in [
            "member",
            "old_model",
            "new_model",
            "old_system_digest",
            "new_system_digest",
        ] {
            transition.remove(field);
        }
        let read: Binding = serde_json::from_value(record).unwrap();
        let read = read.transition.unwrap();
        assert_eq!(read.member, None);
        assert_eq!(read.new_model, None);
    }

    const REFUSED_INPUT: &str =
        r#"{"type":"user","uuid":"u3","message":{"role":"user","content":"refused input"}}"#;
    const IMAGE_INPUT: &str = r#"{"type":"user","uuid":"u3","message":{"role":"user","content":[{"type":"text","text":"see"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}]}}"#;
    const QUEUED_INPUT: &str = r#"{"type":"user","uuid":"u7","message":{"role":"user","content":[{"type":"text","text":"also this, queued with the results"}]}}"#;
    const TURN_INPUT: &str =
        r#"{"type":"user","uuid":"u4","message":{"role":"user","content":"read it"}}"#;
    const CALL_1: &str = r#"{"type":"assistant","uuid":"a4","message":{"id":"msg_3","role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"read","input":{"path":"a"}}]}}"#;
    const THINKING_1: &str = r#"{"type":"assistant","uuid":"a3","message":{"id":"msg_3","role":"assistant","content":[{"type":"thinking","thinking":"hmm","signature":"another-signature"}]}}"#;
    const RESULT_1: &str = r#"{"type":"user","uuid":"u5","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":[{"type":"text","text":"a body the host did not send"}]}]}}"#;
    const API_ERROR: &str = r#"{"type":"assistant","uuid":"a9","isApiErrorMessage":true,"message":{"id":"msg_err","model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"API Error: 429"}]}}"#;
    const MODEL_ANSWER: &str = r#"{"type":"assistant","uuid":"a8","message":{"id":"msg_5","role":"assistant","content":[{"type":"text","text":"answer"}]}}"#;
    /// The one line after the confirmed position, as the tests of damage replace it.
    const FIRST_TAIL_LINE: usize = 5;

    // Lines of a real copy after a refused request, written by the CLI (2.1.329, the previous pin) against the
    // offline mock: the CLI's record of the 429 and the bookkeeping around it, verbatim.
    const CLI_API_ERROR: &str = r##"{"parentUuid":"dcec3d6a-7fd3-4cc8-8f55-f30b742c39bb","isSidechain":false,"type":"assistant","uuid":"15bbf72d-4306-4700-bc6e-4cd0b215ddd8","timestamp":"2026-12-06T04:10:28.355Z","message":{"diagnostics":null,"id":"1c2fe721-a2ba-4042-a927-a1d5a1557f4d","container":null,"model":"<synthetic>","role":"assistant","stop_details":null,"stop_reason":"stop_sequence","stop_sequence":"","type":"message","usage":{"output_tokens_details":null,"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},"service_tier":null,"cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0},"inference_geo":null,"iterations":null,"speed":null,"fallback_credit":null},"content":[{"type":"text","text":"You've hit your 5-hour limit · resets Jan 1, 2100, 12am (UTC)"}],"context_management":null},"apiError":"usage_limit_reached","apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":4102444800,"rateLimitType":"five_hour","isUsingOverage":false}},"quotaLimits":{"status":"rejected","resetsAt":4102444800,"unifiedRateLimitFallbackAvailable":false,"rateLimitType":"five_hour","isUsingOverage":false},"error":"rate_limit","isApiErrorMessage":true,"apiErrorStatus":429,"apiErrorType":"rate_limit_error","perTurnEffort":null,"failedResponseHadNoToolCall":true,"madeBy":"model","userType":"external","entrypoint":"sdk-ts","cwd":"/work","sessionId":"ac44337d-5fc7-4159-a39d-12d81b2ded2f","version":"2.1.329","gitBranch":"HEAD"}"##;
    const CLI_BOOKKEEPING: [&str; 6] = [
        r##"{"type":"queue-operation","operation":"dequeue","timestamp":"2026-12-06T04:10:27.970Z","sessionId":"ac44337d-5fc7-4159-a39d-12d81b2ded2f"}"##,
        r##"{"type":"atis-latch","atis":"","sessionId":"ac44337d-5fc7-4159-a39d-12d81b2ded2f"}"##,
        r##"{"type":"last-prompt","lastPrompt":"first question: summarize the design","leafUuid":"2814f79b-b386-4a2a-9083-317bbee96a3b","sessionId":"ac44337d-5fc7-4159-a39d-12d81b2ded2f"}"##,
        r##"{"type":"tools-used","tools":["mcp__evorch__read"],"sessionId":"ac44337d-5fc7-4159-a39d-12d81b2ded2f"}"##,
        r##"{"parentUuid":"c4cefda2-674f-4022-ad2a-3ad66640a715","isSidechain":false,"attachment":{"type":"session_context","context":{}},"type":"attachment","uuid":"1a42bd3e-4f8a-4b44-93bc-54b98c37d531","timestamp":"2026-12-06T04:10:27.992Z","userType":"external","entrypoint":"sdk-ts","cwd":"/work","sessionId":"ac44337d-5fc7-4159-a39d-12d81b2ded2f","version":"2.1.329","gitBranch":"HEAD"}"##,
        r##"{"type":"api-request-blob","sessionId":"ac44337d-5fc7-4159-a39d-12d81b2ded2f","hash":"c0856d61a4295bbc7720a279d0d161078fef29777889709d8a0cd30a7806ab74","message":{"role":"user","content":[{"type":"text","text":"<system-reminder>\n<total_tokens>15000000 tokens left</total_tokens>\n</system-reminder>\n"},{"type":"text","text":"read it [call-tool:read:{\"path\":\"a.txt\"}]"}]}}"##,
    ];

    fn base_lines() -> Vec<&'static str> {
        vec![USER_1, ASSISTANT_1, USER_2, ASSISTANT_2_TEXT]
    }

    fn base() -> SdkPosition {
        position_of(&transcript(&base_lines())).unwrap()
    }

    /// `lines` after the confirmed position, for a turn in which the host received the
    /// assistant messages `received`.
    fn check(lines: &[&str], received: &[&str]) -> Result<(), RefusedCopyFault> {
        let mut all = base_lines();
        all.extend_from_slice(lines);
        let copy = copy_with(&all);
        let received: Vec<String> = received.iter().map(|id| (*id).to_owned()).collect();
        check_refused_copy(copy.path(), "s", &base(), &received)
    }

    // Given: copies that hold the confirmed position and, after it, only the input of the refused
    //        request (text, image, queued, a result whose body or signature is not the one the
    //        host sent), assistant messages the host received, bookkeeping and the CLI's record
    //        of the API error
    // When: they are checked
    // Then: all are accepted: what the host sent is not compared with the copy
    #[test]
    fn a_copy_without_an_unreceived_answer_is_accepted_whatever_the_inputs_hold() {
        for (lines, received) in [
            (vec![], vec![]),
            (vec![NOISE], vec![]),
            (vec![REFUSED_INPUT], vec![]),
            (vec![REFUSED_INPUT, API_ERROR], vec![]),
            (vec![REFUSED_INPUT, NOISE, API_ERROR], vec![]),
            (vec![IMAGE_INPUT, API_ERROR], vec![]),
            (vec![TURN_INPUT, CALL_1, RESULT_1, API_ERROR], vec!["msg_3"]),
            (
                vec![TURN_INPUT, CALL_1, RESULT_1, QUEUED_INPUT, API_ERROR],
                vec!["msg_3"],
            ),
            (
                vec![TURN_INPUT, THINKING_1, CALL_1, NOISE, RESULT_1, API_ERROR],
                vec!["msg_3"],
            ),
            (vec![API_ERROR, API_ERROR], vec![]),
        ] {
            assert_eq!(check(&lines, &received), Ok(()), "{lines:?}");
        }
    }

    // Given: a copy that holds, after the confirmed position, an assistant message the host did
    //        not receive (an answer, a call, one that merely shares nothing with what it
    //        received), before or after the CLI's record of the refusal
    // When: it is checked
    // Then: it is refused for that line
    #[test]
    fn a_copy_with_an_assistant_message_the_host_did_not_receive_is_refused() {
        let unreceived = |line| Err(RefusedCopyFault::UnreceivedAssistant { line });
        assert_eq!(
            check(&[REFUSED_INPUT, MODEL_ANSWER], &[]),
            unreceived(FIRST_TAIL_LINE + 1)
        );
        assert_eq!(
            check(&[REFUSED_INPUT, API_ERROR, MODEL_ANSWER], &[]),
            unreceived(FIRST_TAIL_LINE + 2)
        );
        assert_eq!(
            check(&[MODEL_ANSWER], &["msg_3"]),
            unreceived(FIRST_TAIL_LINE)
        );
        assert_eq!(
            check(
                &[TURN_INPUT, CALL_1, RESULT_1, MODEL_ANSWER, API_ERROR],
                &["msg_3"]
            ),
            unreceived(FIRST_TAIL_LINE + 3)
        );
        // The one the host did receive is not enough for another that follows it.
        assert_eq!(
            check(
                &[
                    TURN_INPUT,
                    CALL_1,
                    CALL_1.replace("msg_3", "msg_4").as_str()
                ],
                &["msg_3"]
            ),
            unreceived(FIRST_TAIL_LINE + 2)
        );
        // A message received in an earlier turn is not one of this turn's.
        assert_eq!(check(&[ASSISTANT_2_TEXT], &[]), unreceived(FIRST_TAIL_LINE));
    }

    /// The two request lines the CLI wrote (2.1.329) that the other fixtures lack (`api-request`
    /// and `api-request-shape`), verbatim.
    const CLI_REQUEST_LINES: &str = include_str!("testdata/cli_request_lines.jsonl");

    /// Every line of a real copy of the pinned CLI (2.1.355) after a refused request that is not
    /// conversation (including the `api-request-route` kind 2.1.329 did not write), and the CLI's
    /// record of the 429 last, verbatim.
    const CLI_REFUSAL_LINES_2_1_355: &str =
        include_str!("testdata/cli_refusal_lines_2_1_355.jsonl");

    /// The `call-started` line of a real copy of the pinned CLI (2.1.355) that the other fixtures
    /// lack: the CLI writes it after the model's answer holding a tool call, so the copy of a
    /// session refused on its first batch holds it.
    const CLI_CALL_STARTED_LINE_2_1_355: &str =
        include_str!("testdata/cli_call_started_line_2_1_355.jsonl");

    /// The `api-request-blob` line of a real copy of the pinned CLI (2.1.355) and a 5.x model
    /// (`claude-sonnet-5-5`) that records the CLI's own `role: "system"` entry (the
    /// environment, the model's identity and the date) of the request, verbatim.
    const CLI_SYSTEM_BLOB_LINE_2_1_355: &str =
        include_str!("testdata/cli_system_blob_line_2_1_355.jsonl");

    // Given: the lines a real copy holds after a refused request, written by the pinned CLI (its
    //        record of the 429 and every kind of bookkeeping line seen in the offline runs, one
    //        of which carries a `message` of its own)
    // When: they are checked
    // Then: they are accepted, and the pin the list was taken from is the one in use
    #[test]
    fn the_lines_a_real_cli_writes_after_a_refusal_are_accepted() {
        assert_eq!(super::super::limits::PINNED_CLAUDE_CODE, "2.1.355");
        let mut all: Vec<&str> = vec![REFUSED_INPUT];
        all.extend(CLI_BOOKKEEPING);
        all.extend(CLI_REQUEST_LINES.lines());
        all.push(CLI_API_ERROR);
        assert_eq!(check(&all, &[]), Ok(()));
        let mut current: Vec<&str> = vec![REFUSED_INPUT];
        current.extend(CLI_REFUSAL_LINES_2_1_355.lines());
        assert_eq!(check(&current, &[]), Ok(()));
        // The list is the union of what 2.1.329 and 2.1.355 wrote: both sets of lines are real.
        all.extend(CLI_REFUSAL_LINES_2_1_355.lines());
        all.extend(CLI_CALL_STARTED_LINE_2_1_355.lines());
        all.extend(CLI_SYSTEM_BLOB_LINE_2_1_355.lines());
        let kinds: std::collections::BTreeSet<String> = all
            .iter()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        for kind in BOOKKEEPING {
            assert!(kinds.contains(kind), "no real line of the kind {kind}");
        }
        for line in all {
            assert_eq!(check(&[line], &[]), Ok(()), "{line}");
        }
    }

    // Given: lines whose `type` is not one the host knows (an assistant-looking line under an
    //        unknown type, another case, blanks around a known one, an empty or non-plain name)
    // When: they are checked
    // Then: each is refused by name (or as not shown), however much else of it looks sound
    #[test]
    fn a_line_of_a_kind_the_host_does_not_know_is_refused_by_its_name() {
        let assistant = |kind: &str| {
            format!(
                r#"{{"type":"{kind}","uuid":"a9","message":{{"id":"msg_3","role":"assistant","content":[{{"type":"text","text":"x"}}]}}}}"#
            )
        };
        let unknown = |kind: &str| {
            Err(RefusedCopyFault::UnknownLine {
                line: FIRST_TAIL_LINE,
                kind: kind.to_owned(),
            })
        };
        for kind in [
            "system",
            "summary",
            "Assistant",
            "ASSISTANT",
            "User",
            "tool_result",
            "message",
            "queue_operation",
            "api-request-blob2",
        ] {
            assert_eq!(
                check(&[&assistant(kind)], &["msg_3"]),
                unknown(kind),
                "{kind}"
            );
            assert_eq!(
                check(&[&format!(r#"{{"type":"{kind}"}}"#)], &[]),
                unknown(kind),
                "{kind}"
            );
        }
        for kind in ["", " ", "assistant ", " user", "a b", "x\\ny", "名前"] {
            assert_eq!(
                check(&[&assistant(kind)], &["msg_3"]),
                unknown("(not shown)"),
                "{kind:?}"
            );
        }
        let long = "k".repeat(41);
        assert_eq!(check(&[&assistant(&long)], &[]), unknown("(not shown)"));
        // Lines that are not objects, or whose type is not text, have no kind at all.
        for line in [
            "[]",
            "7",
            "null",
            "\"user\"",
            r#"{"type":null}"#,
            r#"{"uuid":"x"}"#,
        ] {
            assert_eq!(
                check(&[line], &[]),
                Err(RefusedCopyFault::Malformed {
                    line: FIRST_TAIL_LINE,
                    what: Damage::NoType
                }),
                "{line}"
            );
        }
    }

    // Given: bookkeeping lines that carry a top-level `message`, and a request blob whose
    //        message is or is not a conversation role
    // When: they are checked
    // Then: only the request blob may carry a message, and only of the role user, assistant or
    //       system (the CLI's own entry of the 5.x models)
    #[test]
    fn only_a_request_blob_may_carry_a_message_among_the_bookkeeping_lines() {
        let with = |kind: &str, message: &str| {
            format!(r#"{{"type":"{kind}","sessionId":"s","message":{message}}}"#)
        };
        let user = r#"{"role":"user","content":[{"type":"text","text":"x"}]}"#;
        for kind in BOOKKEEPING
            .into_iter()
            .filter(|kind| *kind != "api-request-blob")
        {
            for message in [user, "null", "{}", "\"x\""] {
                assert_eq!(
                    check(&[&with(kind, message)], &[]),
                    Err(RefusedCopyFault::Malformed {
                        line: FIRST_TAIL_LINE,
                        what: Damage::BookkeepingMessage
                    }),
                    "{kind} {message}"
                );
            }
        }
        let blob = |message: &str| check(&[&with("api-request-blob", message)], &[]);
        assert_eq!(blob(user), Ok(()));
        assert_eq!(
            blob(r#"{"role":"assistant","content":[{"type":"text","text":"x"}]}"#),
            Ok(())
        );
        assert_eq!(
            check(&[r#"{"type":"api-request-blob","hash":"h"}"#], &[]),
            Ok(())
        );
        assert_eq!(
            blob(r#"{"role":"system","content":[{"type":"text","text":"x"}]}"#),
            Ok(())
        );
        for message in [
            r#"{"content":"x"}"#,
            r#"{"role":7}"#,
            r#"{"role":"User"}"#,
            r#"{"role":"System","content":"x"}"#,
            r#"{"role":" system","content":"x"}"#,
            r#"{"role":"developer","content":"x"}"#,
            r#"{"role":"tool","content":"x"}"#,
        ] {
            assert_eq!(
                blob(message),
                Err(RefusedCopyFault::Malformed {
                    line: FIRST_TAIL_LINE,
                    what: Damage::Role
                }),
                "{message}"
            );
        }
        for message in ["null", "\"x\"", "[]", "7"] {
            assert_eq!(
                blob(message),
                Err(RefusedCopyFault::Malformed {
                    line: FIRST_TAIL_LINE,
                    what: Damage::NoMessage
                }),
                "{message}"
            );
        }
    }

    // Given: lines of the type user or assistant, and of the type of a request blob, whose
    //        message has the role system
    // When: they are checked
    // Then: only the blob is accepted: the role of a conversation line is its type's
    #[test]
    fn the_role_system_is_a_request_blobs_alone() {
        let system = r#"{"role":"system","content":[{"type":"text","text":"x"}]}"#;
        let assistant = r#"{"role":"system","id":"msg_9","content":[{"type":"text","text":"x"}]}"#;
        let line = |kind: &str, message: &str| {
            format!(r#"{{"type":"{kind}","sessionId":"s","message":{message}}}"#)
        };
        assert_eq!(check(&[&line("api-request-blob", system)], &[]), Ok(()));
        for (kind, message) in [("user", system), ("assistant", assistant)] {
            assert_eq!(
                check(&[&line(kind, message)], &["msg_9"]),
                Err(RefusedCopyFault::Malformed {
                    line: FIRST_TAIL_LINE,
                    what: Damage::Role
                }),
                "{kind}"
            );
        }
    }

    // Given: assistant messages the host received, whose blocks are each of the four kinds the
    //        host holds (a text that is empty, a thinking without a signature, a redacted
    //        thinking, a tool call) and blocks of kinds or shapes it does not hold
    // When: they are checked
    // Then: the four are accepted for a message the host received; every other kind or shape is
    //       refused as a block, received or not
    #[test]
    fn an_assistant_message_holds_only_the_four_kinds_of_block_the_host_holds() {
        let line = |block: &str| {
            format!(
                r#"{{"type":"assistant","uuid":"a9","message":{{"id":"msg_3","role":"assistant","content":[{block}]}}}}"#
            )
        };
        for block in [
            r#"{"type":"text","text":""}"#,
            r#"{"type":"text","text":" "}"#,
            r#"{"type":"thinking","thinking":""}"#,
            r#"{"type":"thinking","thinking":"hmm","signature":"s"}"#,
            r#"{"type":"redacted_thinking","data":"opaque"}"#,
            r#"{"type":"tool_use","id":"c1","name":"read","input":{}}"#,
        ] {
            assert_eq!(check(&[&line(block)], &["msg_3"]), Ok(()), "{block}");
        }
        let damaged = Err(RefusedCopyFault::Malformed {
            line: FIRST_TAIL_LINE,
            what: Damage::Block,
        });
        for block in [
            r#"{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}"#,
            r#"{"type":"tool_result","tool_use_id":"c1","content":"x"}"#,
            r#"{"type":"server_tool_use","id":"c1","name":"web","input":{}}"#,
            r#"{"type":"Text","text":"x"}"#,
            r#"{"type":"text"}"#,
            r#"{"type":"text","text":null}"#,
            r#"{"type":"thinking"}"#,
            r#"{"type":"thinking","thinking":7}"#,
            r#"{"type":"redacted_thinking"}"#,
            r#"{"type":"redacted_thinking","data":""}"#,
            r#"{"type":"redacted_thinking","data":" "}"#,
            r#"{"type":"tool_use","name":"read","input":{}}"#,
            r#"{"type":"tool_use","id":"c1","input":{}}"#,
            r#"{"type":"tool_use","id":"c1","name":"read"}"#,
            r#"{"type":"tool_use","id":" ","name":"read","input":{}}"#,
            r#"{"type":"tool_use","id":"c1","name":" ","input":{}}"#,
            r#"{"type":"tool_use","id":"c1","name":"read","input":"x"}"#,
            r#"{"type":"tool_use","id":"c1","name":"read","input":[]}"#,
            r#"{"type":"text","text":"x"},null"#,
        ] {
            assert_eq!(check(&[&line(block)], &["msg_3"]), damaged, "{block}");
            assert_eq!(
                check(&[&line(block)], &[]),
                damaged,
                "{block} (not received)"
            );
        }
    }

    // Given: the CLI's record of the error with a text that is empty or only blanks, with no
    //        text block at all, or with a block of another kind beside it
    // When: it is checked
    // Then: it is not the record (an answer the host did not receive), however it is flagged
    #[test]
    fn the_record_of_an_error_has_text_that_says_something() {
        let unreceived = Err(RefusedCopyFault::UnreceivedAssistant {
            line: FIRST_TAIL_LINE,
        });
        let text = "You've hit your 5-hour limit · resets Jan 1, 2100, 12am (UTC)";
        for replaced in ["\"text\":\"\"", "\"text\":\" \"", "\"text\":\"\\n\\t\""] {
            let line = CLI_API_ERROR.replace(&format!("\"text\":\"{text}\""), replaced);
            assert_ne!(line, CLI_API_ERROR);
            assert_eq!(check(&[&line], &[]), unreceived, "{replaced}");
        }
        let thinking = CLI_API_ERROR.replace(
            "{\"type\":\"text\",",
            "{\"type\":\"thinking\",\"thinking\":\"x\"},{\"type\":\"text\",",
        );
        assert_eq!(check(&[&thinking], &[]), unreceived);
    }

    // Given: lines that carry the API-error flag, or the shape of the CLI's record, but are not
    //        that record
    // When: they are checked
    // Then: each is an assistant message the host did not receive, and is refused as one; the
    //       flag alone, a false flag and another model do not make a line the CLI's record
    #[test]
    fn the_flag_alone_does_not_make_a_line_the_clis_record_of_an_error() {
        let unreceived = |line| Err(RefusedCopyFault::UnreceivedAssistant { line });
        let flag_only = MODEL_ANSWER.replace(
            "\"uuid\":\"a8\"",
            "\"uuid\":\"a8\",\"isApiErrorMessage\":true",
        );
        let not_flagged =
            CLI_API_ERROR.replace("\"isApiErrorMessage\":true", "\"isApiErrorMessage\":false");
        let no_flag = CLI_API_ERROR.replace("\"isApiErrorMessage\":true,", "");
        let other_model = CLI_API_ERROR.replace("<synthetic>", "claude-sonnet-4-6");
        let no_model = CLI_API_ERROR.replace("\"model\":\"<synthetic>\",", "");
        let with_call = CLI_API_ERROR.replace(
            "\"content\":[{\"type\":\"text\",",
            "\"content\":[{\"type\":\"tool_use\",\"id\":\"c\",\"name\":\"read\",\"input\":{}},{\"type\":\"text\",",
        );
        for line in [
            &flag_only,
            &not_flagged,
            &no_flag,
            &other_model,
            &no_model,
            &with_call,
        ] {
            assert_eq!(check(&[line], &[]), unreceived(FIRST_TAIL_LINE), "{line}");
        }
        // The host did receive a message with that ID: it is its own, flag or not.
        assert_eq!(check(&[&flag_only], &["msg_5"]), Ok(()));
    }

    // Given: a copy whose confirmed part was changed, cut short, damaged or is not there.
    // When: it is checked against the confirmed position.
    // Then: it is refused, even when the refusal's entries follow.
    #[test]
    fn a_tampered_shortened_unreadable_or_missing_copy_is_refused() {
        let baseline = base();
        let altered = ASSISTANT_2_TEXT.replace("first block", "other block");
        for lines in [
            vec![USER_1, ASSISTANT_1, USER_2, &altered],
            vec![
                USER_1,
                ASSISTANT_1,
                USER_2,
                &altered,
                REFUSED_INPUT,
                API_ERROR,
            ],
            vec![USER_1, ASSISTANT_1, REFUSED_INPUT, ASSISTANT_2_TEXT],
        ] {
            let copy = copy_with(&lines);
            let verdict = check_refused_copy(copy.path(), "s", &baseline, &[]);
            assert!(
                matches!(verdict, Err(RefusedCopyFault::ConfirmedPartDiffers(_))),
                "{lines:?}: {verdict:?}"
            );
        }
        let short = copy_with(&[USER_1, ASSISTANT_1, USER_2]);
        assert_eq!(
            check_refused_copy(short.path(), "s", &baseline, &[]),
            Err(RefusedCopyFault::Shorter)
        );
        let cut = &ASSISTANT_2_TEXT[..ASSISTANT_2_TEXT.len() - 9];
        let torn = copy_with(&[USER_1, ASSISTANT_1, USER_2, cut]);
        assert_eq!(
            check_refused_copy(torn.path(), "s", &baseline, &[]),
            Err(RefusedCopyFault::NotJson {
                line: 4,
                category: serde_json::error::Category::Eof
            })
        );
        let nothing = tempfile::tempdir().unwrap();
        assert_eq!(
            check_refused_copy(nothing.path(), "s", &baseline, &[]),
            Err(RefusedCopyFault::Missing)
        );
        let blocked = tempfile::tempdir().unwrap();
        std::fs::write(blocked.path().join("projects"), b"not a directory").unwrap();
        assert!(matches!(
            check_refused_copy(blocked.path(), "s", &baseline, &[]),
            Err(RefusedCopyFault::Missing | RefusedCopyFault::Unreadable(_))
        ));
        // A line after the position that is not JSON is as unreadable as one before it.
        assert_eq!(
            check(&["{not json"], &[]),
            Err(RefusedCopyFault::NotJson {
                line: FIRST_TAIL_LINE,
                category: serde_json::error::Category::Syntax
            })
        );
    }

    // Given: lines after the confirmed position that do not have the type, role, ID or content
    //        they must (each otherwise as sound as a line that is accepted)
    // When: they are checked
    // Then: each is refused as damaged for its own reason, not skipped or read as what it
    //       resembles; the CLI's record of the API error is held to the same rules
    #[test]
    fn a_line_after_the_position_that_is_not_what_it_claims_to_be_is_refused() {
        let damaged = |what| {
            Err(RefusedCopyFault::Malformed {
                line: FIRST_TAIL_LINE,
                what,
            })
        };
        let line = |text: &str| text.to_owned();
        let cases: Vec<(String, Damage)> = vec![
            // No type: not bookkeeping, a line that does not say what it is.
            (
                line(
                    r#"{"uuid":"a8","message":{"id":"msg_5","role":"assistant","content":[{"type":"text","text":"answer"}]}}"#,
                ),
                Damage::NoType,
            ),
            (
                line(r#"{"type":7,"message":{"role":"user","content":"x"}}"#),
                Damage::NoType,
            ),
            // No message object.
            (line(r#"{"type":"user","uuid":"u9"}"#), Damage::NoMessage),
            (
                line(r#"{"type":"user","uuid":"u9","message":"x"}"#),
                Damage::NoMessage,
            ),
            (
                line(r#"{"type":"assistant","uuid":"a9","message":null}"#),
                Damage::NoMessage,
            ),
            // No role, another role than the type, a role that is not text.
            (
                line(r#"{"type":"user","uuid":"u9","message":{"content":"x"}}"#),
                Damage::Role,
            ),
            (
                line(r#"{"type":"user","uuid":"u9","message":{"role":"assistant","content":"x"}}"#),
                Damage::Role,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"role":"user","id":"msg_3","content":[{"type":"text","text":"x"}]}}"#,
                ),
                Damage::Role,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"msg_3","content":[{"type":"text","text":"x"}]}}"#,
                ),
                Damage::Role,
            ),
            (
                line(r#"{"type":"user","uuid":"u9","message":{"role":1,"content":"x"}}"#),
                Damage::Role,
            ),
            // An assistant message with no ID, an empty one, one that is not text.
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"role":"assistant","content":[{"type":"text","text":"x"}]}}"#,
                ),
                Damage::NoId,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"","role":"assistant","content":[{"type":"text","text":"x"}]}}"#,
                ),
                Damage::NoId,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":3,"role":"assistant","content":[{"type":"text","text":"x"}]}}"#,
                ),
                Damage::NoId,
            ),
            // An assistant message with empty content, none, or content that is not blocks.
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"msg_3","role":"assistant","content":[]}}"#,
                ),
                Damage::NoContent,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"msg_3","role":"assistant"}}"#,
                ),
                Damage::NoContent,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"msg_3","role":"assistant","content":"x"}}"#,
                ),
                Damage::NoContent,
            ),
            // Blanks are not names or IDs, and a block that is not a block is not content.
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"  ","role":"assistant","content":[{"type":"text","text":"x"}]}}"#,
                ),
                Damage::NoId,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"msg_3","role":"assistant","content":[null]}}"#,
                ),
                Damage::Block,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"msg_3","role":"assistant","content":["text"]}}"#,
                ),
                Damage::Block,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"msg_3","role":"assistant","content":[{}]}}"#,
                ),
                Damage::Block,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"msg_3","role":"assistant","content":[{"type":" "}]}}"#,
                ),
                Damage::Block,
            ),
            (
                line(
                    r#"{"type":"assistant","uuid":"a9","message":{"id":"msg_3","role":"assistant","content":[{"type":"text"}]}}"#,
                ),
                Damage::Block,
            ),
            (
                API_ERROR.replace(
                    "\"content\":[{\"type\":\"text\",\"text\":\"API Error: 429\"}]",
                    "\"content\":[null]",
                ),
                Damage::Block,
            ),
            (
                CLI_API_ERROR.replace(
                    "\"id\":\"1c2fe721-a2ba-4042-a927-a1d5a1557f4d\"",
                    "\"id\":\" \"",
                ),
                Damage::NoId,
            ),
            // The API-error record is an assistant entry like any other for these rules, and its
            // flag is a boolean.
            (API_ERROR.replace("\"id\":\"msg_err\",", ""), Damage::NoId),
            (
                API_ERROR.replace(
                    "\"content\":[{\"type\":\"text\",\"text\":\"API Error: 429\"}]",
                    "\"content\":[]",
                ),
                Damage::NoContent,
            ),
            (
                API_ERROR.replace("\"role\":\"assistant\"", "\"role\":\"user\""),
                Damage::Role,
            ),
            (
                API_ERROR.replace(
                    "\"isApiErrorMessage\":true",
                    "\"isApiErrorMessage\":\"true\"",
                ),
                Damage::ErrorFlag,
            ),
            (
                API_ERROR.replace("\"isApiErrorMessage\":true", "\"isApiErrorMessage\":1"),
                Damage::ErrorFlag,
            ),
        ];
        for (text, what) in &cases {
            assert_eq!(check(&[text], &["msg_3"]), damaged(*what), "{text}");
        }
        // A damaged line later in the tail is found as well, at its own line.
        assert_eq!(
            check(&[REFUSED_INPUT, cases[5].0.as_str()], &[]),
            Err(RefusedCopyFault::Malformed {
                line: FIRST_TAIL_LINE + 1,
                what: Damage::Role
            })
        );
    }

    /// `value` with the field at `path` removed, nulled, or replaced by each wrong type.
    fn replacements() -> Vec<Option<serde_json::Value>> {
        vec![
            None,
            Some(serde_json::json!(null)),
            Some(serde_json::json!(7)),
            Some(serde_json::json!(true)),
            Some(serde_json::json!({})),
            Some(serde_json::json!("")),
            Some(serde_json::json!(" ")),
            Some(serde_json::json!([])),
            Some(serde_json::json!([null])),
        ]
    }

    fn mutated(
        value: &serde_json::Value,
        path: &[&str],
        replacement: Option<serde_json::Value>,
    ) -> serde_json::Value {
        let (last, parents) = path.split_last().unwrap();
        let mut copy = value.clone();
        let mut at = &mut copy;
        for key in parents {
            at = &mut at[*key];
        }
        match replacement {
            None => {
                at.as_object_mut().unwrap().remove(*last);
            }
            Some(replacement) => at[*last] = replacement,
        }
        copy
    }

    fn mutations(value: &serde_json::Value, path: &[&str]) -> Vec<String> {
        replacements()
            .into_iter()
            .map(|replacement| mutated(value, path, replacement).to_string())
            .collect()
    }

    // Given: a sound user line and a sound API-error line after the position, and each of their
    //        fields removed, nulled and given the wrong type in turn
    // When: each copy is checked
    // Then: a field the check relies on (type, message, role, ID, content, the flag) is
    //       enforced for every mutation (the one exception: a flag that is gone makes the line
    //       an answer the host did not receive, which is refused as that); a field it does not
    //       rely on (uuid, timestamps, the body of an input) is not compared, whatever it holds
    #[test]
    fn each_field_the_check_relies_on_is_enforced_and_no_other_is_compared() {
        let user: serde_json::Value = serde_json::from_str(REFUSED_INPUT).unwrap();
        let api_error: serde_json::Value = serde_json::from_str(API_ERROR).unwrap();
        let real_error: serde_json::Value = serde_json::from_str(CLI_API_ERROR).unwrap();
        let relied_on: [(&serde_json::Value, &[&str]); 14] = [
            (&user, &["type"]),
            (&user, &["message"]),
            (&user, &["message", "role"]),
            (&api_error, &["type"]),
            (&api_error, &["message"]),
            (&api_error, &["message", "role"]),
            (&api_error, &["message", "id"]),
            (&api_error, &["message", "content"]),
            (&api_error, &["message", "model"]),
            (&real_error, &["type"]),
            (&real_error, &["message", "role"]),
            (&real_error, &["message", "id"]),
            (&real_error, &["message", "content"]),
            (&real_error, &["message", "model"]),
        ];
        for (sound, path) in relied_on {
            assert!(check(&[&sound.to_string()], &[]).is_ok(), "{path:?} sound");
            for mutated in mutations(sound, path) {
                assert!(
                    check(&[&mutated], &[]).is_err(),
                    "{path:?} was not enforced: {mutated}"
                );
            }
        }
        // The flag: gone or of another type, the line is not the CLI's record of the error.
        for mutated in mutations(&api_error, &["isApiErrorMessage"]) {
            let verdict = check(&[&mutated], &[]);
            let value: serde_json::Value = serde_json::from_str(&mutated).unwrap();
            if value["isApiErrorMessage"] == serde_json::json!(true) {
                continue;
            }
            assert!(verdict.is_err(), "the flag was not enforced: {mutated}");
        }
        // What the host sent is not compared: any change of these is accepted.
        let not_compared: [(&serde_json::Value, &[&str]); 5] = [
            (&user, &["uuid"]),
            (&user, &["message", "content"]),
            (&api_error, &["uuid"]),
            (&api_error, &["parentUuid"]),
            (&api_error, &["timestamp"]),
        ];
        for (sound, path) in not_compared {
            for mutated in mutations(sound, path) {
                assert_eq!(
                    check(&[&mutated], &[]),
                    Ok(()),
                    "{path:?} was compared: {mutated}"
                );
            }
        }
    }

    // Given: a sound assistant message the host received for each block kind, and each field of
    //        its block removed, nulled and given the wrong type, blank and empty values in turn
    // When: each is checked
    // Then: a field of the kind is enforced for every value that is not what the kind reads (a
    //       text for the text fields, a non blank text for the names, an object for the input),
    //       and a value that is what it reads is accepted, whatever it says
    #[test]
    fn each_field_of_each_block_kind_is_enforced_by_the_type_it_is_read_as() {
        let line = |block: &serde_json::Value| {
            serde_json::json!({
                "type": "assistant",
                "uuid": "a9",
                "message": {"id": "msg_3", "role": "assistant", "content": [block]}
            })
            .to_string()
        };
        // (the sound block, the field, whether a value is one the kind reads for that field)
        type Reads = fn(&serde_json::Value) -> bool;
        let any_text: Reads = |value| value.is_string();
        let named: Reads = |value| value.as_str().is_some_and(|text| !text.trim().is_empty());
        let object: Reads = |value| value.is_object();
        let blocks: [(serde_json::Value, &str, Reads); 7] = [
            (
                serde_json::json!({"type": "text", "text": "x"}),
                "text",
                any_text,
            ),
            (
                serde_json::json!({"type": "thinking", "thinking": "x"}),
                "thinking",
                any_text,
            ),
            (
                serde_json::json!({"type": "redacted_thinking", "data": "x"}),
                "data",
                named,
            ),
            (
                serde_json::json!({"type": "tool_use", "id": "c", "name": "n", "input": {}}),
                "id",
                named,
            ),
            (
                serde_json::json!({"type": "tool_use", "id": "c", "name": "n", "input": {}}),
                "name",
                named,
            ),
            (
                serde_json::json!({"type": "tool_use", "id": "c", "name": "n", "input": {}}),
                "input",
                object,
            ),
            // The kind itself: any other value is no kind of block the host holds.
            (
                serde_json::json!({"type": "text", "text": "x"}),
                "type",
                |_| false,
            ),
        ];
        for (block, field, reads) in blocks {
            assert_eq!(check(&[&line(&block)], &["msg_3"]), Ok(()), "{block}");
            for replacement in replacements() {
                let value = replacement.clone().unwrap_or(serde_json::Value::Null);
                let expected_ok = replacement.is_some() && reads(&value);
                let changed = mutated(&block, &[field], replacement);
                let verdict = check(&[&line(&changed)], &["msg_3"]);
                assert_eq!(
                    verdict.is_ok(),
                    expected_ok,
                    "{field}: {changed} -> {verdict:?}"
                );
                if !expected_ok {
                    assert_eq!(
                        verdict,
                        Err(RefusedCopyFault::Malformed {
                            line: FIRST_TAIL_LINE,
                            what: Damage::Block
                        }),
                        "{field}: {changed}"
                    );
                }
            }
        }
    }
}
