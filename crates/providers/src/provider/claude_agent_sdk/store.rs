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

use super::protocol::PROTOCOL_VERSION;
use crate::Message;

/// Raised whenever the file changes. A record of another format is refused, not
/// migrated (pre-v1 compatibility policy).
pub(super) const BINDING_FORMAT: u32 = 2;
const BINDING_FILE: &str = "binding.json";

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
    /// The session took the run over at a summary boundary and holds no history yet: it has not
    /// been sent the boundary's first request, or that send had started (see [`Awaiting`]). Saved
    /// in the write that names the session and cleared by the first save after its answer; a
    /// record without one (every record before this field) is read as awaiting nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting: Option<super::intent::Awaiting>,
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
}

/// Why a record is not resumed in place. Each case a restore can meet is its own variant, so
/// what the host does next (resume, a summary continuation once one is connected, or a
/// refusal that stays) never depends on the wording of a reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Cause {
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
    /// The host's results do not line up with the batch the record names.
    BatchMismatch(BatchFault),
    /// No unanswered call and no confirmed SDK position either: nothing explains it.
    UnexplainedNoSdk,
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

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} Recovery: {}", self.reason, self.recovery)
    }
}

const RECOVER_NEW_RUN: &str = "this run cannot continue on the Claude Agent SDK backend in this build (structured reseeding comes later); start a new run or thread, or switch the profile to the native backend. No tool was run again.";
const RECOVER_VERSION: &str = "run it under the build and bundle that started it, or start a new run or thread; no session is handed to another version or account.";
const RECOVER_OWNER: &str = "stop the other core that holds this run, or wait for it to finish; the record is left as it is.";
const RECOVER_OUTCOME: &str = "the unanswered tool calls stay with the host's outcome-unknown record and are not dispatched again; start a new run or thread to continue the work.";
const RECOVER_FIRST_REQUEST: &str = "the record is left as it is and nothing is sent again; start a new run or thread to continue the work. The checkpoint stays committed and no tool was run again.";
const RECOVER_COMPLETED: &str = "no summary continuation is connected in this build.";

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
        if let Some(awaiting) = self.awaiting.as_ref() {
            // A session that awaits the boundary's first request holds no history to resume.
            return Err(if awaiting.sent {
                self.first_request_unknown(awaiting)
            } else {
                self.awaiting_first_request(awaiting)
            });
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
                    Some(confirmed) if found.iter().all(|r| r.cause == Cause::CatalogChanged) => {
                        if let Err(refusal) = self.check_transcript(confirmed, &transcript()) {
                            found.push(refusal);
                        }
                    }
                    Some(_) => {}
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
    fn check_ownership(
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
        if !self.versions.same_transcript_writer(now.versions) {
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
        if self.model != now.model
            || self.system_digest != now.system_digest
            || self.max_output_tokens != now.max_output_tokens
            || self.effort.as_deref() != now.effort
        {
            found.push(refuse(
                Cause::SettingsChanged,
                format!(
                    "The model, instructions, output limit or reasoning effort of {run} differ from the session's."
                ),
                RECOVER_NEW_RUN,
            ));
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
    ) -> Result<Option<super::intent::Awaiting>, Refusal> {
        let Some(awaiting) = self.awaiting.clone() else {
            return Ok(None);
        };
        self.check_ownership(run_id, own_pid, holder_alive)?;
        if awaiting.sent {
            return Err(self.first_request_unknown(&awaiting));
        }
        Ok(Some(awaiting))
    }

    fn first_request_unknown(&self, awaiting: &super::intent::Awaiting) -> Refusal {
        refuse(
            Cause::FirstRequestUnknown,
            format!(
                "{} stopped after the first request of its summary boundary (checkpoint {}) had started; nothing proves whether the model received it, so it is not sent again, to this session or to another.",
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
                "Start a new run or thread to continue; no result is lost and no tool runs again. The {} tool call(s) of its last step finished on the host, but their results never reached its SDK session.",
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
            "The SDK session copy and record of {run_id} are missing, but the run has history."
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

    /// Reads the record. `Ok(None)` is "no record"; a record that cannot be read or
    /// parsed is a refusal for this run alone.
    pub(super) fn read(&self) -> Result<Option<Binding>, Refusal> {
        let path = self.0.join(BINDING_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(refuse(
                    Cause::RecordUnreadable,
                    format!(
                        "The session record {} cannot be read: {error}.",
                        path.display()
                    ),
                    RECOVER_NEW_RUN,
                ));
            }
        };
        serde_json::from_slice(&bytes).map(Some).map_err(|error| {
            refuse(
                Cause::RecordUnparsable,
                format!(
                    "The session record {} cannot be parsed: {error}.",
                    path.display()
                ),
                RECOVER_NEW_RUN,
            )
        })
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

    /// Ends a run's directory. A run that is deleted (its thread is gone) leaves nothing.
    ///
    /// A run that only ended (it can be continued under the same ID) never has a summary
    /// boundary classified here: whether a boundary is unfinished, was refused for certain or has
    /// an unknown outcome is decided by the run's next request, from the records a restart finds.
    /// So the two records that decision reads, `binding.json` and `intent.json`, stay byte for
    /// byte when any of these holds: a boundary record exists, the session record says a session
    /// awaits its first request (started or not), or the session record cannot be read (nothing
    /// is removed then). A boundary session whose first request was answered awaits nothing and
    /// is as finished as any run. Everything else (the transcript copy and the scratch
    /// directories) goes with the processes; with none of those holding, the whole directory
    /// goes.
    ///
    /// # Errors
    /// What could not be read or removed.
    pub(super) fn reclaim(&self, end: End) -> std::io::Result<()> {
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
        if !(boundary_record || unfinished) {
            return self.remove();
        }
        let entries = match std::fs::read_dir(&self.0) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if name == BINDING_FILE || name == super::intent::INTENT_FILE {
                continue;
            }
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
        Ok(())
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
                    .map_err(|error| Transcript::Unreadable(error.to_string()));
            }
            Ok(_) => {}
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

/// What the copy of a session whose last request was refused for certain holds beyond what the
/// host sent and received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefusedCopy {
    /// Nothing of the refused request: the copy is the one the host's records describe, which a
    /// resume can carry as it is.
    Unchanged,
    /// The input of the refused request (all or part of it) and the CLI's own record of the
    /// refusal, nothing else.
    Refusal,
}

/// A block of a user entry as the host sent it, or as the copy holds it. Only text can be stated
/// both ways; an image, or a result with an image, is not one (the CLI is not known to write it
/// back as it was given), so a request that carries one is no ground for a summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Sent {
    Text(String),
    Result {
        call_id: String,
        is_error: bool,
        text: Vec<String>,
    },
}

/// One entry of the conversation the host has sent or received since the last completed turn, as
/// the host stated it when it happened (never read back from the copy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Logged {
    User(Vec<Sent>),
    /// A whole assistant message of the SDK: its ID and the key of each block.
    Assistant {
        id: String,
        blocks: Vec<String>,
    },
}

/// The turn the host has not seen the end of: the position of the copy when it began, and what
/// each completed step of it has sent and received since, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OpenTurn {
    pub base: SdkPosition,
    pub entries: Vec<Logged>,
}

/// Why a copy is not what the host's records of the refused attempt describe.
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
    #[error("entry {index} of the open turn in the copy is not what the host sent or received")]
    TurnDiffers { index: usize },
    #[error("the copy holds {0} after the open turn, which the refused request does not explain")]
    Unexplained(Unexplained),
}

/// What an entry after the host's records is, when the refusal does not explain it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum Unexplained {
    #[error("no input of the refused request")]
    NoInput,
    #[error("an answer of the model")]
    ModelOutput,
    #[error("a tool call")]
    ToolCall,
    #[error("an entry after the record of the refusal")]
    AfterRefusal,
    #[error("an input that is neither text nor a text result")]
    Input,
    #[error("the result of a call the refused request did not carry, or one given twice")]
    Result,
    #[error("an input that is not the one the refused request carried")]
    AttemptDiffers,
    #[error("an entry whose type or required field is damaged")]
    Malformed,
}

/// The position of a copy that holds nothing: what a session the host started from nothing has
/// until its first request is written.
pub(super) fn empty_position() -> SdkPosition {
    position_of("").unwrap_or_default()
}

/// An entry of the copy after the confirmed position, as far as the host can state it.
enum Seen {
    Entry(Logged),
    ApiError,
}

/// The text blocks of a tool result's content. The content must be there, and be a string or
/// blocks that are text with a text: a result whose shape cannot be read is not the host's.
fn result_texts(content: &serde_json::Value) -> Result<Vec<String>, Unexplained> {
    match content {
        serde_json::Value::String(text) => Ok(vec![text.clone()]),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .map(|block| match block["type"].as_str() {
                Some("text") => block["text"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or(Unexplained::Malformed),
                Some(_) => Err(Unexplained::Input),
                None => Err(Unexplained::Malformed),
            })
            .collect(),
        _ => Err(Unexplained::Malformed),
    }
}

/// `is_error` of a tool result: absent is false, anything but a boolean is a damaged entry.
fn is_error_of(block: &serde_json::Value) -> Result<bool, Unexplained> {
    match block.get("is_error") {
        None => Ok(false),
        Some(serde_json::Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(Unexplained::Malformed),
    }
}

/// The blocks of a user entry. Types and required fields are checked first (a block that names
/// no kind, a text that is not text, a result without a call ID or with an `is_error` that is not
/// a boolean is damaged, and is not read as something that happens to compare equal); only then
/// is a string content, which the CLI writes for a plain input, read as the one text block.
fn user_blocks(content: &serde_json::Value) -> Result<Vec<Sent>, Unexplained> {
    if let Some(text) = content.as_str() {
        return Ok(vec![Sent::Text(text.to_owned())]);
    }
    let blocks = content.as_array().ok_or(Unexplained::Malformed)?;
    if blocks.is_empty() {
        return Err(Unexplained::Input);
    }
    blocks
        .iter()
        .map(|block| match block["type"].as_str() {
            Some("text") => block["text"]
                .as_str()
                .map(|text| Sent::Text(text.to_owned()))
                .ok_or(Unexplained::Malformed),
            Some("tool_result") => Ok(Sent::Result {
                call_id: block["tool_use_id"]
                    .as_str()
                    .ok_or(Unexplained::Malformed)?
                    .to_owned(),
                is_error: is_error_of(block)?,
                text: result_texts(&block["content"])?,
            }),
            Some(_) => Err(Unexplained::Input),
            None => Err(Unexplained::Malformed),
        })
        .collect()
}

/// The CLI's record of an API error: an assistant entry with a message whose content is text
/// blocks with a text. Anything the record is not required to have is damage; a block of another
/// kind is an answer of the model.
fn api_error_ok(message: &serde_json::Value) -> Result<(), Unexplained> {
    let blocks = message["content"]
        .as_array()
        .filter(|blocks| !blocks.is_empty())
        .ok_or(Unexplained::Malformed)?;
    for block in blocks {
        match block["type"].as_str() {
            Some("text") if block["text"].is_string() => {}
            Some("text") | None => return Err(Unexplained::Malformed),
            Some(_) => return Err(Unexplained::ModelOutput),
        }
    }
    Ok(())
}

/// The entries of the copy after the confirmed position. The lines of one assistant message are
/// one entry, and consecutive user entries are one (the CLI may write the results of a batch as
/// one entry or as several). Each entry is validated (a message that is an object, an
/// `isApiErrorMessage` that is a boolean, an assistant message with an ID and blocks that name
/// their kind) before it is normalized into what the host states.
fn seen_entries(tail: &[(usize, serde_json::Value)]) -> Result<Vec<Seen>, Unexplained> {
    let mut out: Vec<Seen> = Vec::new();
    for (_, entry) in tail {
        let message = &entry["message"];
        if !message.is_object() {
            return Err(Unexplained::Malformed);
        }
        if entry["type"] == "assistant" {
            let api_error = match entry.get("isApiErrorMessage") {
                None => false,
                Some(serde_json::Value::Bool(flag)) => *flag,
                Some(_) => return Err(Unexplained::Malformed),
            };
            if api_error {
                api_error_ok(message)?;
                out.push(Seen::ApiError);
                continue;
            }
            let id = message["id"].as_str().ok_or(Unexplained::Malformed)?;
            let keys = message["content"]
                .as_array()
                .ok_or(Unexplained::Malformed)?
                .iter()
                .map(|block| super::convert::strict_block_key(block).ok_or(Unexplained::Malformed))
                .collect::<Result<Vec<_>, _>>()?;
            match out.last_mut() {
                Some(Seen::Entry(Logged::Assistant { id: last, blocks })) if last == id => {
                    blocks.extend(keys);
                }
                _ => out.push(Seen::Entry(Logged::Assistant {
                    id: id.to_owned(),
                    blocks: keys,
                })),
            }
        } else {
            let blocks = user_blocks(&message["content"])?;
            match out.last_mut() {
                Some(Seen::Entry(Logged::User(held))) => held.extend(blocks),
                _ => out.push(Seen::Entry(Logged::User(blocks))),
            }
        }
    }
    Ok(out)
}

fn results_of(blocks: &[Sent]) -> Vec<&Sent> {
    let mut results: Vec<&Sent> = blocks
        .iter()
        .filter(|block| matches!(block, Sent::Result { .. }))
        .collect();
    results.sort_by(|a, b| match (a, b) {
        (Sent::Result { call_id: a, .. }, Sent::Result { call_id: b, .. }) => a.cmp(b),
        _ => std::cmp::Ordering::Equal,
    });
    results
}

fn texts_of(blocks: &[Sent]) -> Vec<&Sent> {
    blocks
        .iter()
        .filter(|block| matches!(block, Sent::Text(_)))
        .collect()
}

/// The copy's entry is what the host stated: the same texts in order and the same results (the
/// results of one batch in either order).
fn same_entry(got: &Logged, want: &Logged) -> bool {
    match (got, want) {
        (Logged::User(got), Logged::User(want)) => {
            texts_of(got) == texts_of(want) && results_of(got) == results_of(want)
        }
        (got, want) => got == want,
    }
}

/// The user entry the copy holds for the refused request is the request's input, all of it or
/// the part that was written before the refusal (the results of a batch one by one).
fn attempt_explained(got: &[Sent], want: &[Sent]) -> Result<(), Unexplained> {
    let (got_texts, want_texts) = (texts_of(got), texts_of(want));
    if !got_texts.is_empty() && got_texts != want_texts {
        return Err(Unexplained::AttemptDiffers);
    }
    let want_results = results_of(want);
    let mut answered: Vec<&str> = Vec::new();
    for held in results_of(got) {
        let Sent::Result { call_id, .. } = held else {
            continue;
        };
        if answered.contains(&call_id.as_str()) {
            return Err(Unexplained::Result);
        }
        answered.push(call_id);
        match want_results
            .iter()
            .find(|sent| matches!(sent, Sent::Result { call_id: id, .. } if id == call_id))
        {
            None => return Err(Unexplained::Result),
            Some(sent) if *sent != held => return Err(Unexplained::AttemptDiffers),
            Some(_) => {}
        }
    }
    Ok(())
}

/// Checks the copy of a session whose last request was refused for certain against what the
/// host itself sent and received (never against what the copy says of itself):
///
/// 1. the first `base.entries` conversation entries are exactly the position the host confirmed
///    at the end of the last completed turn;
/// 2. the entries of the open turn that follow are exactly what the host sent and received in its
///    completed steps (`logged`), in order, with nothing missing and nothing added;
/// 3. what remains is only the input of the refused request (`attempt`: all of it, or the part
///    written before the refusal, each block exactly as sent), then at most the CLI's one
///    record of the API error (an assistant entry flagged `isApiErrorMessage`, text only).
///
/// An answer of the model, a tool call, a result of another call, an input that differs from the
/// one sent, or anything after the record of the refusal is not explained by a refused request.
pub(super) fn check_refused_copy(
    config_dir: &Path,
    session_id: &str,
    base: &SdkPosition,
    logged: &[Logged],
    attempt: &[Sent],
) -> Result<RefusedCopy, RefusedCopyFault> {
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
    let mut conversation: Vec<(usize, serde_json::Value)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let entry: serde_json::Value =
            serde_json::from_str(line).map_err(|error| RefusedCopyFault::NotJson {
                line: index + 1,
                category: error.classify(),
            })?;
        if matches!(entry["type"].as_str(), Some("user" | "assistant")) {
            conversation.push((index, entry));
        }
    }
    let confirmed = usize::try_from(base.entries).unwrap_or(usize::MAX);
    if conversation.len() < confirmed {
        return Err(RefusedCopyFault::Shorter);
    }
    let cut = conversation
        .get(confirmed)
        .map_or(lines.len(), |(index, _)| *index);
    let prefix = position_of(&lines[..cut].join("\n")).map_err(RefusedCopyFault::Unreadable)?;
    if &prefix != base {
        return Err(RefusedCopyFault::ConfirmedPartDiffers(mismatch(
            &prefix, base,
        )));
    }
    let seen = seen_entries(&conversation[confirmed..]).map_err(RefusedCopyFault::Unexplained)?;
    let mut seen = seen.into_iter();
    for (index, want) in logged.iter().enumerate() {
        match seen.next() {
            Some(Seen::Entry(got)) if same_entry(&got, want) => {}
            _ => return Err(RefusedCopyFault::TurnDiffers { index }),
        }
    }
    let Some(first) = seen.next() else {
        return Ok(RefusedCopy::Unchanged);
    };
    match first {
        Seen::Entry(Logged::User(got)) => {
            attempt_explained(&got, attempt).map_err(RefusedCopyFault::Unexplained)?;
        }
        Seen::ApiError => {
            return Err(RefusedCopyFault::Unexplained(Unexplained::NoInput));
        }
        Seen::Entry(Logged::Assistant { blocks, .. }) => {
            let calls = blocks.iter().any(|key| key.starts_with("tool_use:"));
            return Err(RefusedCopyFault::Unexplained(if calls {
                Unexplained::ToolCall
            } else {
                Unexplained::ModelOutput
            }));
        }
    }
    match seen.next() {
        None => {}
        Some(Seen::ApiError) => {
            if seen.next().is_some() {
                return Err(RefusedCopyFault::Unexplained(Unexplained::AfterRefusal));
            }
        }
        Some(Seen::Entry(Logged::Assistant { blocks, .. })) => {
            let calls = blocks.iter().any(|key| key.starts_with("tool_use:"));
            return Err(RefusedCopyFault::Unexplained(if calls {
                Unexplained::ToolCall
            } else {
                Unexplained::ModelOutput
            }));
        }
        Some(Seen::Entry(Logged::User(_))) => {
            return Err(RefusedCopyFault::Unexplained(Unexplained::AfterRefusal));
        }
    }
    Ok(RefusedCopy::Refusal)
}

/// The position of the transcript copy, if it holds the whole of the assistant message
/// `message_id` (the response the host just confirmed) as its last one. One assistant message
/// is written as several lines, one per content block, so the ID of the last line alone does
/// not say the message is complete: its blocks must be the ones the SDK reported.
pub(super) fn confirmed_position(
    config_dir: &Path,
    session_id: &str,
    message_id: &str,
    blocks: &[String],
) -> Result<SdkPosition, String> {
    // One read: the fingerprint and the blocks are of the same bytes.
    let text = transcript_text(config_dir, session_id)
        .map_err(|_| "the transcript copy is missing or unreadable".to_owned())?;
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
    Ok(found)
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
    // Then: each is a version candidate naming exactly the parts that differ; the transcript
    // is not read (the copy was written by a writer this build does not trust)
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
                    || panic!("the copy of another writer is not read"),
                )
                .unwrap_err();
            assert_eq!(
                refusal.cause,
                candidate_of(Reason::VersionDifference(fields.clone()))
            );
            assert_eq!(refusal.finding(), Some(Finding::VersionDifference(fields)));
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
        let mut other = settled();
        other.format = BINDING_FORMAT + 1;
        assert_eq!(cause(judge_plain(&other, conversation)), Cause::OtherFormat);
        let mut other = settled();
        other.run_id = "run-2".into();
        assert_eq!(cause(judge_plain(&other, conversation)), Cause::OtherRun);
    }

    // Given: a record whose session awaits the boundary's first request, not started and
    //        started, held by a live foreign core in one case
    // When: it is judged for a resume, and for the restart of the awaiting session
    // Then: it is never resumed: a started send is its own cause (the outcome is unknown, the
    //       owner's check comes first), a send not started is its own cause, a record of the
    //       restart's own judgement is returned only for the one not started, and a live
    //       foreign owner ends every judgement first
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
        let alive = |pid: u32| pid == 77;
        let foreign = Binding {
            holder: 77,
            ..record(true)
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
                .judge_awaiting("run-1", 10, &|_| false)
                .unwrap(),
            Some(awaiting(false))
        );
        assert_eq!(
            settled().judge_awaiting("run-1", 10, &|_| false).unwrap(),
            None
        );
        let refused = record(true)
            .judge_awaiting("run-1", 10, &|_| false)
            .unwrap_err();
        assert_eq!(refused.cause, Cause::FirstRequestUnknown);
        let refused = foreign.judge_awaiting("run-1", 10, &alive).unwrap_err();
        assert_eq!(refused.cause, Cause::ForeignHolder);
        let other_run = Binding {
            run_id: "run-2".into(),
            ..record(false)
        };
        let refused = other_run
            .judge_awaiting("run-1", 10, &|_| false)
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
            .judge_awaiting("run-1", 10, &|_| false)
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
                && refusal.recovery.contains("summary continuation"),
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
    const TURN_INPUT: &str =
        r#"{"type":"user","uuid":"u4","message":{"role":"user","content":"read it"}}"#;
    const CALL_1: &str = r#"{"type":"assistant","uuid":"a4","message":{"id":"msg_3","role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"read","input":{"path":"a"}}]}}"#;
    const CALLS_1_AND_2: [&str; 2] = [
        r#"{"type":"assistant","uuid":"a4","message":{"id":"msg_3","role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"read","input":{"path":"a"}}]}}"#,
        r#"{"type":"assistant","uuid":"a5","message":{"id":"msg_3","role":"assistant","content":[{"type":"tool_use","id":"call-2","name":"read","input":{"path":"b"}}]}}"#,
    ];
    const RESULT_1: &str = r#"{"type":"user","uuid":"u5","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":[{"type":"text","text":"out"}]}]}}"#;
    const RESULT_2: &str = r#"{"type":"user","uuid":"u6","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-2","content":[{"type":"text","text":"out 2"}]}]}}"#;
    const CALL_3: &str = r#"{"type":"assistant","uuid":"a6","message":{"id":"msg_4","role":"assistant","content":[{"type":"tool_use","id":"call-3","name":"read","input":{"path":"c"}}]}}"#;
    const API_ERROR: &str = r#"{"type":"assistant","uuid":"a9","isApiErrorMessage":true,"message":{"id":"msg_err","role":"assistant","content":[{"type":"text","text":"API Error: 429"}]}}"#;
    const MODEL_ANSWER: &str = r#"{"type":"assistant","uuid":"a8","message":{"id":"msg_5","role":"assistant","content":[{"type":"text","text":"answer"}]}}"#;

    fn base_lines() -> Vec<&'static str> {
        vec![USER_1, ASSISTANT_1, USER_2, ASSISTANT_2_TEXT]
    }

    fn base() -> SdkPosition {
        position_of(&transcript(&base_lines())).unwrap()
    }

    fn s_text(text: &str) -> Sent {
        Sent::Text(text.to_owned())
    }

    fn s_result(call: &str, texts: &[&str], is_error: bool) -> Sent {
        Sent::Result {
            call_id: call.to_owned(),
            is_error,
            text: texts.iter().map(|t| (*t).to_owned()).collect(),
        }
    }

    // Written out, not built with the code under test.
    fn call_entry(id: &str, call: &str, path: &str) -> Logged {
        Logged::Assistant {
            id: id.to_owned(),
            blocks: vec![format!(
                "tool_use:{{\"id\":\"{call}\",\"input\":{{\"path\":\"{path}\"}},\"name\":\"read\"}}"
            )],
        }
    }

    /// `lines` after the confirmed position: the copy of a turn whose steps are `logged`, whose
    /// refused request carried `attempt`.
    fn check(
        lines: &[&str],
        logged: &[Logged],
        attempt: &[Sent],
    ) -> Result<RefusedCopy, RefusedCopyFault> {
        let mut all = base_lines();
        all.extend_from_slice(lines);
        let copy = copy_with(&all);
        check_refused_copy(copy.path(), "s", &base(), logged, attempt)
    }

    fn new_turn() -> (Vec<Logged>, Vec<Sent>) {
        (Vec::new(), vec![s_text("refused input")])
    }

    fn open_batch() -> (Vec<Logged>, Vec<Sent>) {
        (
            vec![
                Logged::User(vec![s_text("read it")]),
                call_entry("msg_3", "call-1", "a"),
            ],
            vec![s_result("call-1", &["out"], false)],
        )
    }

    fn after_one_result() -> (Vec<Logged>, Vec<Sent>) {
        (
            vec![
                Logged::User(vec![s_text("read it")]),
                call_entry("msg_3", "call-1", "a"),
                Logged::User(vec![s_result("call-1", &["out"], false)]),
                call_entry("msg_4", "call-3", "c"),
            ],
            vec![s_result("call-3", &["out 3"], false)],
        )
    }

    // Given: a copy that holds what the host sent and received and nothing else of the refused
    // request, or the whole or part of its input, and the CLI's record of the refusal.
    // When: it is checked against the host's own records.
    // Then: it is accepted as an untouched copy or as a refusal.
    #[test]
    fn a_copy_of_a_refused_request_is_what_the_host_sent_plus_the_refusal_only() {
        let (logged, attempt) = new_turn();
        assert_eq!(check(&[], &logged, &attempt), Ok(RefusedCopy::Unchanged));
        assert_eq!(
            check(&[NOISE], &logged, &attempt),
            Ok(RefusedCopy::Unchanged)
        );
        for tail in [
            &[REFUSED_INPUT][..],
            &[REFUSED_INPUT, API_ERROR],
            &[REFUSED_INPUT, NOISE, API_ERROR],
        ] {
            assert_eq!(check(tail, &logged, &attempt), Ok(RefusedCopy::Refusal));
        }
        // The results of an open batch.
        let (logged, attempt) = open_batch();
        let turn = [TURN_INPUT, CALL_1];
        assert_eq!(check(&turn, &logged, &attempt), Ok(RefusedCopy::Unchanged));
        for tail in [
            vec![TURN_INPUT, CALL_1, RESULT_1],
            vec![TURN_INPUT, CALL_1, RESULT_1, API_ERROR],
            vec![TURN_INPUT, CALL_1, NOISE, RESULT_1, NOISE, API_ERROR],
        ] {
            assert_eq!(
                check(&tail, &logged, &attempt),
                Ok(RefusedCopy::Refusal),
                "{tail:?}"
            );
        }
        // The second step of the turn: the first step's input and answer are part of the record.
        let (logged, attempt) = after_one_result();
        for tail in [
            vec![TURN_INPUT, CALL_1, RESULT_1, CALL_3, RESULT_3],
            vec![TURN_INPUT, CALL_1, RESULT_1, CALL_3, RESULT_3, API_ERROR],
        ] {
            assert_eq!(
                check(&tail, &logged, &attempt),
                Ok(RefusedCopy::Refusal),
                "{tail:?}"
            );
        }
    }

    const RESULT_3: &str = r#"{"type":"user","uuid":"u7","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-3","content":[{"type":"text","text":"out 3"}]}]}}"#;

    // Given: a batch of two calls answered by one request
    // When: the copy holds both results in either order, one entry each or together, or one only
    // Then: each is accepted
    #[test]
    fn the_results_of_one_batch_may_be_written_in_any_order_and_one_by_one() {
        let logged = vec![
            Logged::User(vec![s_text("read it")]),
            Logged::Assistant {
                id: "msg_3".to_owned(),
                blocks: vec![
                    "tool_use:{\"id\":\"call-1\",\"input\":{\"path\":\"a\"},\"name\":\"read\"}"
                        .to_owned(),
                    "tool_use:{\"id\":\"call-2\",\"input\":{\"path\":\"b\"},\"name\":\"read\"}"
                        .to_owned(),
                ],
            },
        ];
        let attempt = vec![
            s_result("call-1", &["out"], false),
            s_result("call-2", &["out 2"], false),
        ];
        let together = r#"{"type":"user","uuid":"u8","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-2","content":[{"type":"text","text":"out 2"}]},{"type":"tool_result","tool_use_id":"call-1","content":[{"type":"text","text":"out"}]}]}}"#;
        let turn = [TURN_INPUT, CALLS_1_AND_2[0], CALLS_1_AND_2[1]];
        for tail in [
            vec![RESULT_1, RESULT_2],
            vec![RESULT_2, RESULT_1],
            vec![together],
            vec![RESULT_2],
            vec![RESULT_1, RESULT_2, API_ERROR],
        ] {
            let lines: Vec<&str> = turn.iter().chain(tail.iter()).copied().collect();
            assert_eq!(
                check(&lines, &logged, &attempt),
                Ok(RefusedCopy::Refusal),
                "{tail:?}"
            );
        }
    }

    // Given: a copy that differs from the host's records at the end, or inside the open turn
    // When: it is checked
    // Then: each difference is refused for its own reason
    #[test]
    fn a_copy_that_the_hosts_records_do_not_explain_is_refused_for_its_own_reason() {
        use Unexplained::*;
        let swapped =
            r#"{"type":"user","uuid":"u3","message":{"role":"user","content":"another input"}}"#;
        let (logged, attempt) = new_turn();
        for (tail, want) in [
            (vec![API_ERROR], NoInput),
            (vec![swapped], AttemptDiffers),
            (vec![REFUSED_INPUT, MODEL_ANSWER], ModelOutput),
            (vec![REFUSED_INPUT, CALL_3], ToolCall),
            (vec![REFUSED_INPUT, API_ERROR, REFUSED_INPUT], AfterRefusal),
            (vec![REFUSED_INPUT, API_ERROR, API_ERROR], AfterRefusal),
            (vec![MODEL_ANSWER], ModelOutput),
        ] {
            assert_eq!(
                check(&tail, &logged, &attempt),
                Err(RefusedCopyFault::Unexplained(want)),
                "{tail:?}"
            );
        }
        let (logged, attempt) = open_batch();
        let turn = [TURN_INPUT, CALL_1];
        fn with<'a>(turn: &[&'a str], extra: &[&'a str]) -> Vec<&'a str> {
            turn.iter().chain(extra.iter()).copied().collect()
        }
        let other_body = RESULT_1.replace("\"out\"", "\"changed\"");
        let error_flag = RESULT_1.replace(
            "\"tool_use_id\":\"call-1\"",
            "\"tool_use_id\":\"call-1\",\"is_error\":true",
        );
        let extra_text = RESULT_1.replace("}]}}", "},{\"type\":\"text\",\"text\":\"extra\"}]}}");
        let other_call = RESULT_1.replace("call-1", "call-9");
        let twice = [RESULT_1, RESULT_1];
        let image = RESULT_1.replace(
            "{\"type\":\"text\",\"text\":\"out\"}",
            "{\"type\":\"image\",\"source\":{}}",
        );
        for (tail, want) in [
            (vec![other_body.as_str()], AttemptDiffers),
            (vec![error_flag.as_str()], AttemptDiffers),
            (vec![extra_text.as_str()], AttemptDiffers),
            (vec![other_call.as_str()], Result),
            (twice.to_vec(), Result),
            (vec![image.as_str()], Input),
            (vec![RESULT_1, MODEL_ANSWER], ModelOutput),
            (vec![RESULT_1, CALL_3], ToolCall),
        ] {
            assert_eq!(
                check(&with(&turn, &tail), &logged, &attempt),
                Err(RefusedCopyFault::Unexplained(want)),
                "{tail:?}"
            );
        }
        // Inside the open turn: an earlier input or answer that is not what the host sent, one
        // missing, one added.
        let other_turn_input = TURN_INPUT.replace("read it", "read that");
        let other_call_args = CALL_1.replace("\"a\"", "\"z\"");
        let other_msg = CALL_1.replace("msg_3", "msg_9");
        for (lines, index) in [
            (vec![other_turn_input.as_str(), CALL_1, RESULT_1], 0),
            (vec![TURN_INPUT, other_call_args.as_str(), RESULT_1], 1),
            (vec![TURN_INPUT, other_msg.as_str(), RESULT_1], 1),
            (vec![TURN_INPUT], 1),
            (vec![CALL_1, RESULT_1], 0),
        ] {
            assert_eq!(
                check(&lines, &logged, &attempt),
                Err(RefusedCopyFault::TurnDiffers { index }),
                "{lines:?}"
            );
        }
        // A first-step answer that was changed, and an added entry, in a turn of two steps.
        let (logged, attempt) = after_one_result();
        let other_result = RESULT_1.replace("\"out\"", "\"changed\"");
        for lines in [
            vec![TURN_INPUT, CALL_1, other_result.as_str(), CALL_3, RESULT_3],
            vec![TURN_INPUT, CALL_1, CALL_3, RESULT_3],
        ] {
            assert!(
                matches!(
                    check(&lines, &logged, &attempt),
                    Err(RefusedCopyFault::TurnDiffers { .. })
                ),
                "{lines:?}"
            );
        }
        let swapped_attempt = RESULT_3.replace("\"out 3\"", "\"out 4\"");
        assert_eq!(
            check(
                &[
                    TURN_INPUT,
                    CALL_1,
                    RESULT_1,
                    CALL_3,
                    swapped_attempt.as_str()
                ],
                &logged,
                &attempt
            ),
            Err(RefusedCopyFault::Unexplained(AttemptDiffers))
        );
    }

    // Given: a copy whose confirmed part was changed, cut short, damaged or is not there.
    // When: it is checked against the confirmed position.
    // Then: it is refused, even when what the host sent and the refusal's entries follow.
    #[test]
    fn a_tampered_shortened_unreadable_or_missing_copy_is_refused() {
        let (logged, attempt) = new_turn();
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
            let verdict = check_refused_copy(copy.path(), "s", &baseline, &logged, &attempt);
            assert!(
                matches!(verdict, Err(RefusedCopyFault::ConfirmedPartDiffers(_))),
                "{lines:?}: {verdict:?}"
            );
        }
        let short = copy_with(&[USER_1, ASSISTANT_1, USER_2]);
        assert_eq!(
            check_refused_copy(short.path(), "s", &baseline, &logged, &attempt),
            Err(RefusedCopyFault::Shorter)
        );
        let cut = &ASSISTANT_2_TEXT[..ASSISTANT_2_TEXT.len() - 9];
        let torn = copy_with(&[USER_1, ASSISTANT_1, USER_2, cut]);
        assert_eq!(
            check_refused_copy(torn.path(), "s", &baseline, &logged, &attempt),
            Err(RefusedCopyFault::NotJson {
                line: 4,
                category: serde_json::error::Category::Eof
            })
        );
        let nothing = tempfile::tempdir().unwrap();
        assert_eq!(
            check_refused_copy(nothing.path(), "s", &baseline, &logged, &attempt),
            Err(RefusedCopyFault::Missing)
        );
        let blocked = tempfile::tempdir().unwrap();
        std::fs::write(blocked.path().join("projects"), b"not a directory").unwrap();
        assert!(matches!(
            check_refused_copy(blocked.path(), "s", &baseline, &logged, &attempt),
            Err(RefusedCopyFault::Missing | RefusedCopyFault::Unreadable(_))
        ));
    }

    // Given: copy entries whose type or a required field is damaged, in a way that would still
    //        compare equal to a sound entry once normalized
    // When: they are checked as the refused request's input, its refusal or a step of the turn
    // Then: each is refused as damaged, not read as the sound entry it resembles
    #[test]
    fn a_damaged_entry_is_refused_before_it_is_normalized() {
        let (logged, attempt) = open_batch();
        let turn = [TURN_INPUT, CALL_1];
        let with = |extra: &[&str]| -> Vec<String> {
            turn.iter()
                .chain(extra)
                .map(|line| (*line).to_owned())
                .collect()
        };
        let run = |lines: &[String]| {
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            check(&lines, &logged, &attempt)
        };
        let damaged = Err(RefusedCopyFault::Unexplained(Unexplained::Malformed));
        // `is_error` that is not a boolean reads as false when defaulted.
        for flag in ["\"false\"", "0", "null", "[]"] {
            let line = RESULT_1.replace(
                "\"tool_use_id\":\"call-1\"",
                &format!("\"tool_use_id\":\"call-1\",\"is_error\":{flag}"),
            );
            assert_eq!(run(&with(&[&line])), damaged, "is_error {flag}");
        }
        // A result with no call ID, a content that is neither text nor blocks, a text block with
        // no text, a block with no kind.
        let no_id = RESULT_1.replace("\"tool_use_id\":\"call-1\",", "");
        let no_content =
            RESULT_1.replace(",\"content\":[{\"type\":\"text\",\"text\":\"out\"}]", "");
        let number_content = RESULT_1.replace("[{\"type\":\"text\",\"text\":\"out\"}]", "7");
        let no_text = RESULT_1.replace(",\"text\":\"out\"", "");
        let no_kind =
            RESULT_1.replace("{\"type\":\"text\",\"text\":\"out\"}", "{\"text\":\"out\"}");
        for line in [&no_id, &no_content, &number_content, &no_text, &no_kind] {
            assert_eq!(run(&with(&[line])), damaged, "{line}");
        }
        // The refusal record without a message, with content that is not text, with a flag that
        // is not a boolean.
        let no_message = r#"{"type":"assistant","uuid":"a9","isApiErrorMessage":true}"#;
        let no_blocks = API_ERROR.replace(
            "\"content\":[{\"type\":\"text\",\"text\":\"API Error: 429\"}]",
            "\"content\":[]",
        );
        let no_error_text = API_ERROR.replace(",\"text\":\"API Error: 429\"", "");
        let flag_text = API_ERROR.replace(
            "\"isApiErrorMessage\":true",
            "\"isApiErrorMessage\":\"true\"",
        );
        for line in [no_message, &no_blocks, &no_error_text, &flag_text] {
            assert_eq!(run(&with(&[RESULT_1, line])), damaged, "{line}");
        }
        // An entry with no message, or whose message is not an object.
        let user_no_message = r#"{"type":"user","uuid":"u9"}"#;
        let user_text_message = r#"{"type":"user","uuid":"u9","message":"x"}"#;
        for line in [user_no_message, user_text_message] {
            assert_eq!(run(&with(&[line])), damaged, "{line}");
        }
        // An assistant step of the turn with no ID, with no content, with a block of no kind.
        let no_msg_id = CALL_1.replace("\"id\":\"msg_3\",", "");
        let no_content_blocks = CALL_1.replace(
            "\"content\":[{\"type\":\"tool_use\",\"id\":\"call-1\",\"name\":\"read\",\"input\":{\"path\":\"a\"}}]",
            "\"content\":\"x\"",
        );
        let no_block_kind = CALL_1.replace("\"type\":\"tool_use\",", "");
        for line in [&no_msg_id, &no_content_blocks, &no_block_kind] {
            let lines = [TURN_INPUT, line.as_str(), RESULT_1];
            assert_eq!(check(&lines, &logged, &attempt), damaged, "{line}");
        }
    }

    // Given: a step of the open turn that carries a thinking block, and a copy that holds the
    //        same thinking text under another signature
    // When: the copy is checked against what the host received
    // Then: it is refused (the signature is opaque provider state the model is shown again)
    #[test]
    fn a_thinking_blocks_signature_is_part_of_what_the_host_received() {
        const THINKING_CALL: &str = r#"{"type":"assistant","uuid":"a4","message":{"id":"msg_3","role":"assistant","content":[{"type":"thinking","thinking":"hmm","signature":"sig-1"}]}}"#;
        let logged = vec![
            Logged::User(vec![s_text("read it")]),
            Logged::Assistant {
                id: "msg_3".to_owned(),
                blocks: vec![
                    "thinking:hmm|sig-1".to_owned(),
                    "tool_use:{\"id\":\"call-1\",\"input\":{\"path\":\"a\"},\"name\":\"read\"}"
                        .to_owned(),
                ],
            },
        ];
        let attempt = vec![s_result("call-1", &["out"], false)];
        let tool_use_line = r#"{"type":"assistant","uuid":"a5","message":{"id":"msg_3","role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"read","input":{"path":"a"}}]}}"#;
        let sound = [TURN_INPUT, THINKING_CALL, tool_use_line, RESULT_1];
        assert_eq!(check(&sound, &logged, &attempt), Ok(RefusedCopy::Refusal));
        let resigned = THINKING_CALL.replace("sig-1", "sig-2");
        let unsigned = THINKING_CALL.replace(",\"signature\":\"sig-1\"", "");
        let bad_signature = THINKING_CALL.replace("\"sig-1\"", "7");
        for line in [&resigned, &unsigned, &bad_signature] {
            let lines = [TURN_INPUT, line.as_str(), tool_use_line, RESULT_1];
            let verdict = check(&lines, &logged, &attempt);
            assert!(
                matches!(
                    verdict,
                    Err(RefusedCopyFault::TurnDiffers { index: 1 })
                        | Err(RefusedCopyFault::Unexplained(Unexplained::Malformed))
                ),
                "{line}: {verdict:?}"
            );
        }
        assert_eq!(
            check(
                &[TURN_INPUT, resigned.as_str(), tool_use_line, RESULT_1],
                &logged,
                &attempt
            ),
            Err(RefusedCopyFault::TurnDiffers { index: 1 })
        );
    }
}
