//! Local issue previews and a global durable send fence. No external effects
//! execute inside these transactions. Storage callers supply preprocessed text
//! and never pass the raw observation payload to this ledger.

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{
    Database, StorageError,
    improvement::{ImprovementObservation, ImprovementStatus, improvement_observation_in},
    usage::FailedAttempt,
};

/// Producer identifier of setup reports (`issue_report::Producer::SetupSupport`;
/// the host asserts that they agree). A setup draft is bound by a
/// [`SetupBinding`] and a candidate draft by a [`CandidateBinding`], never the
/// other way round.
pub const SETUP_PRODUCER: &str = "setup_support";

/// Producer identifier of free-text reports a person wrote. Such a draft is bound by a
/// [`ManualBinding`]; neither a candidate nor a setup draft may use this producer.
pub const MANUAL_PRODUCER: &str = "manual_report";

#[derive(Clone, PartialEq, Eq)]
pub struct IssueScope {
    pub principal_method: String,
    pub principal_subject: String,
    pub project: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateBinding {
    pub storage_project: String,
    pub candidate: String,
    pub revision: u64,
    pub latest_candidate: String,
    pub latest_revision: u64,
    pub occurrences: u64,
}

impl CandidateBinding {
    pub fn from_observation(observed: &ImprovementObservation) -> Self {
        Self {
            storage_project: observed.selected.project.clone(),
            candidate: observed.selected.id.clone(),
            revision: crate::management::improvement_revision(&observed.selected),
            latest_candidate: observed.latest_id.clone(),
            latest_revision: observed.latest_revision,
            occurrences: observed.occurrences,
        }
    }

    fn current(&self, conn: &Connection) -> Result<bool, StorageError> {
        Ok(
            improvement_observation_in(conn, &self.storage_project, &self.candidate)?.is_some_and(
                |current| {
                    current.latest_status != ImprovementStatus::Dismissed
                        && current.selected.status != ImprovementStatus::Dismissed
                        && Self::from_observation(&current) == *self
                },
            ),
        )
    }
}

/// What a setup draft was prepared from. It names the evidence by opaque
/// references and hashes only: no summary text, path or request text is kept.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupBinding {
    /// The core epoch that issued the summary; a restart invalidates it.
    pub epoch: String,
    pub summary_ref: String,
    /// Identifies the summary version and its selected failure's source.
    pub fingerprint: String,
    /// Settings mode and destination the user confirmed against.
    pub settings_digest: String,
    /// Whether a recorded failure was selected; if so the proof names its row.
    pub selected: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DraftBinding {
    Candidate(CandidateBinding),
    Setup(SetupBinding),
    Manual(ManualBinding),
}

/// What a free-text draft was prepared from. It holds no text: `request` is a fingerprint
/// of the request that made it, so a second request quoting the same reference with other
/// content is told apart from a replay of the first.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualBinding {
    /// The core epoch that prepared the draft; a restart invalidates it.
    pub epoch: String,
    /// Settings mode and destination the person confirmed against.
    pub settings_digest: String,
    pub request: String,
}

/// The exact usage-ledger row a selected setup failure came from.
#[derive(Clone)]
pub struct ExactFailure {
    pub project_id: String,
    pub project_root: String,
    pub thread: String,
    pub run: String,
    pub request_id: String,
    pub matches: Arc<dyn Fn(&FailedAttempt) -> bool + Send + Sync>,
}

/// Evidence the host produces immediately before a setup draft is saved or
/// claimed. It is never stored. `live` must be a short in-memory check (no
/// locks held across I/O, no file or process access): it runs inside the
/// writer's transaction.
#[derive(Clone)]
pub struct SetupProof {
    pub binding: SetupBinding,
    pub live: Arc<dyn Fn() -> bool + Send + Sync>,
    pub exact: Option<ExactFailure>,
}

impl SetupBinding {
    fn current(
        &self,
        conn: &Connection,
        epoch: &str,
        proof: Option<&SetupProof>,
    ) -> Result<bool, StorageError> {
        let Some(proof) = proof else {
            return Ok(false);
        };
        if self.epoch != epoch
            || proof.binding != *self
            || self.selected != proof.exact.is_some()
            || !(proof.live)()
        {
            return Ok(false);
        }
        let Some(exact) = &proof.exact else {
            return Ok(true);
        };
        let rows = crate::repo::usage::scoped_failed_attempts(
            conn,
            &exact.project_id,
            &exact.project_root,
            &exact.thread,
            &exact.run,
            Some(&exact.request_id),
        )?;
        Ok(rows.is_some_and(|rows| rows.len() == 1 && (exact.matches)(&rows[0])))
    }
}

impl DraftBinding {
    fn current(
        &self,
        conn: &Connection,
        producer: &str,
        epoch: &str,
        proof: Option<&SetupProof>,
    ) -> Result<bool, StorageError> {
        match self {
            Self::Candidate(binding) => Ok(producer != SETUP_PRODUCER
                && producer != MANUAL_PRODUCER
                && proof.is_none()
                && binding.current(conn)?),
            Self::Setup(binding) => {
                Ok(producer == SETUP_PRODUCER && binding.current(conn, epoch, proof)?)
            }
            Self::Manual(binding) => {
                Ok(producer == MANUAL_PRODUCER && proof.is_none() && binding.epoch == epoch)
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftSnapshot {
    pub binding: DraftBinding,
    pub mode: DraftMode,
    pub repository: String,
    pub title: String,
    pub body: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DraftMode {
    Confirm,
    Auto,
}

#[derive(Clone)]
pub struct DraftRecord {
    pub draft_ref: String,
    pub scope: IssueScope,
    pub producer: String,
    pub problem_key: String,
    pub digest: String,
    pub snapshot: DraftSnapshot,
}

#[derive(Clone)]
pub struct Attempt {
    pub id: String,
    pub epoch: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Receipt {
    pub repository: String,
    pub issue_number: u64,
    pub issue_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotSentReason {
    MissingGh,
    AuthFailed,
    CreateNotStarted,
    Stale,
}

impl NotSentReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::MissingGh => "missing-gh",
            Self::AuthFailed => "auth-failed",
            Self::CreateNotStarted => "create-not-started",
            Self::Stale => "stale",
        }
    }

    fn parse(value: Option<&str>) -> Result<Self, StorageError> {
        match value {
            Some("missing-gh") => Ok(Self::MissingGh),
            Some("auth-failed") => Ok(Self::AuthFailed),
            Some("create-not-started") => Ok(Self::CreateNotStarted),
            Some("stale") => Ok(Self::Stale),
            _ => Err(invalid_record()),
        }
    }
}

pub enum Finish {
    Sent {
        issue_number: u64,
        issue_url: String,
    },
    NotSent(NotSentReason),
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DraftState {
    Ready,
    Sending { attempt_id: String },
    Sent(Receipt),
    AlreadySent(Receipt),
    NotSent(NotSentReason),
    Unknown,
    Stale,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    Acquired,
    NotFound,
    Refused(DraftState),
}

pub struct ClaimRequest {
    pub scope: IssueScope,
    pub draft_ref: String,
    pub digest: String,
    pub attempt: Attempt,
    /// Required for a setup draft, absent for a candidate draft.
    pub setup: Option<SetupProof>,
}

pub struct FinishRequest {
    pub producer: String,
    pub problem_key: String,
    pub attempt: Attempt,
    pub result: Finish,
}

/// The nullable preview is independent of the persistent ref and send fence.
/// Keep at most 16 previews per (producer, principal method, subject, project),
/// valid for 24 hours. A new save clears expired previews, replaces same-problem
/// previews and then evicts oldest first. Reads and claims never perform cleanup.
const PREVIEW_LIMIT: i64 = 16;
const PREVIEW_TTL_NS: i64 = 24 * 60 * 60 * 1_000_000_000;

#[derive(Debug, PartialEq, Eq)]
pub enum SaveDraft {
    Saved(DraftState),
    Replay,
    NotFound,
    Stale,
}

pub enum Lookup {
    Found(Box<StoredSubmission>),
    Missing,
    NotFound,
}

pub struct StoredSubmission {
    /// Present only while a preview can still be claimed.
    pub draft: Option<DraftRecord>,
    pub state: DraftState,
    pub resolution: Option<ResolutionTarget>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResolutionTarget {
    pub attempt_id: String,
    pub repository: String,
}

fn now_ns() -> Result<i64, StorageError> {
    crate::system_time_to_ns(std::time::SystemTime::now())
}

impl Database {
    pub fn issue_submission(
        &self,
        scope: &IssueScope,
        draft_ref: &str,
        epoch: &str,
    ) -> Result<Lookup, StorageError> {
        self.issue_submission_at(scope, draft_ref, epoch, now_ns()?)
    }

    fn issue_submission_at(
        &self,
        scope: &IssueScope,
        draft_ref: &str,
        epoch: &str,
        now: i64,
    ) -> Result<Lookup, StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(reference) = load_ref(&tx, draft_ref)? else {
            return Ok(Lookup::Missing);
        };
        if reference.scope != *scope {
            return Ok(Lookup::NotFound);
        }
        let fence = load_fence(&tx, &reference)?;
        // A snapshot this build cannot read (an older layout or an unknown
        // binding kind) leaves only its own ref without a preview: it reads as
        // stale, and no other ref or the send fence is affected.
        let draft = match load_preview(&tx, &reference, draft_ref, now) {
            Err(StorageError::Serialization(_)) => None,
            other => other?,
        };
        let state = state(
            fence.as_ref(),
            draft_ref,
            reference.attempted || draft.is_none(),
            epoch,
        )?;
        let resolution = fence
            .filter(|f| f.same_scope && f.resolvable(epoch))
            .map(|f| ResolutionTarget {
                attempt_id: f.attempt_id,
                repository: f.repository,
            });
        Ok(Lookup::Found(Box::new(StoredSubmission {
            draft: if state == DraftState::Ready {
                draft
            } else {
                None
            },
            state,
            resolution,
        })))
    }
}

fn invalid_record() -> StorageError {
    StorageError::Serialization("invalid stored issue submission".into())
}

struct DraftRef {
    scope: IssueScope,
    producer: String,
    problem_key: String,
    attempted: bool,
}

fn load_ref(conn: &Connection, draft_ref: &str) -> Result<Option<DraftRef>, StorageError> {
    Ok(conn.query_row(
        "SELECT principal_method, principal_subject, project_scope, producer, problem_key, attempted
         FROM issue_submission_drafts WHERE draft_ref=?1",
        [draft_ref],
        |row| Ok(DraftRef {
            scope: IssueScope {
                principal_method: row.get(0)?, principal_subject: row.get(1)?, project: row.get(2)?,
            },
            producer: row.get(3)?, problem_key: row.get(4)?, attempted: row.get(5)?,
        }),
    ).optional()?)
}

fn load_preview(
    conn: &Connection,
    reference: &DraftRef,
    draft_ref: &str,
    now: i64,
) -> Result<Option<DraftRecord>, StorageError> {
    let row = conn
        .query_row(
            "SELECT digest, snapshot FROM issue_submission_drafts
         WHERE draft_ref=?1 AND created_at_ns>?2",
            params![draft_ref, now.saturating_sub(PREVIEW_TTL_NS)],
            |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    row.map(|(digest, snapshot)| {
        Ok(DraftRecord {
            draft_ref: draft_ref.into(),
            scope: reference.scope.clone(),
            producer: reference.producer.clone(),
            problem_key: reference.problem_key.clone(),
            digest,
            snapshot: serde_json::from_str(&snapshot).map_err(|_| invalid_record())?,
        })
    })
    .transpose()
}

struct Fence {
    status: String,
    draft_ref: String,
    epoch: String,
    repository: String,
    number: Option<String>,
    url: Option<String>,
    failure: Option<String>,
    attempt_id: String,
    same_scope: bool,
}

impl Fence {
    fn resolvable(&self, epoch: &str) -> bool {
        self.status == "unknown" || (self.status == "sending" && self.epoch != epoch)
    }
}

fn load_fence(conn: &Connection, reference: &DraftRef) -> Result<Option<Fence>, StorageError> {
    Ok(conn.query_row(
        "SELECT f.status, f.draft_ref, f.core_epoch, f.repository, f.issue_number, f.issue_url,
                f.failure, f.attempt_id,
                EXISTS(SELECT 1 FROM issue_submission_drafts AS owner WHERE owner.draft_ref=f.draft_ref
                       AND owner.producer=f.producer AND owner.problem_key=f.problem_key
                       AND owner.principal_method=?3 AND owner.principal_subject=?4 AND owner.project_scope=?5)
         FROM issue_submissions AS f WHERE f.producer=?1 AND f.problem_key=?2",
        params![reference.producer, reference.problem_key, reference.scope.principal_method,
                reference.scope.principal_subject, reference.scope.project],
        |row| Ok(Fence {
            status: row.get(0)?, draft_ref: row.get(1)?, epoch: row.get(2)?, repository: row.get(3)?,
            number: row.get(4)?, url: row.get(5)?, failure: row.get(6)?, attempt_id: row.get(7)?,
            same_scope: row.get(8)?,
        }),
    ).optional()?)
}

fn state(
    fence: Option<&Fence>,
    draft_ref: &str,
    stale: bool,
    epoch: &str,
) -> Result<DraftState, StorageError> {
    let empty = if stale {
        DraftState::Stale
    } else {
        DraftState::Ready
    };
    let Some(fence) = fence else { return Ok(empty) };
    let own = fence.draft_ref == draft_ref;
    Ok(match fence.status.as_str() {
        "sending" if fence.epoch == epoch => DraftState::Sending {
            attempt_id: fence.attempt_id.clone(),
        },
        "sending" | "unknown" => DraftState::Unknown,
        "not_sent" if own => DraftState::NotSent(NotSentReason::parse(fence.failure.as_deref())?),
        "not_sent" => empty,
        "sent" => {
            let receipt = Receipt {
                repository: fence.repository.clone(),
                issue_number: fence
                    .number
                    .as_deref()
                    .and_then(|s| s.parse().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(invalid_record)?,
                issue_url: fence.url.clone().ok_or_else(invalid_record)?,
            };
            if own {
                DraftState::Sent(receipt)
            } else {
                DraftState::AlreadySent(receipt)
            }
        }
        _ => return Err(invalid_record()),
    })
}

pub(crate) fn save_draft(
    conn: &Connection,
    draft: &DraftRecord,
    epoch: &str,
    proof: Option<&SetupProof>,
) -> Result<SaveDraft, StorageError> {
    save_draft_with_clock(conn, draft, epoch, proof, now_ns)
}

fn save_draft_with_clock(
    conn: &Connection,
    draft: &DraftRecord,
    epoch: &str,
    proof: Option<&SetupProof>,
    clock: impl FnOnce() -> Result<i64, StorageError>,
) -> Result<SaveDraft, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if let Some(existing) = load_ref(&tx, &draft.draft_ref)? {
        return Ok(if existing.scope == draft.scope {
            SaveDraft::Replay
        } else {
            SaveDraft::NotFound
        });
    }
    if !draft
        .snapshot
        .binding
        .current(&tx, &draft.producer, epoch, proof)?
    {
        return Ok(SaveDraft::Stale);
    }
    let reference = DraftRef {
        scope: draft.scope.clone(),
        producer: draft.producer.clone(),
        problem_key: draft.problem_key.clone(),
        attempted: false,
    };
    let fence = load_fence(&tx, &reference)?;
    let state = state(fence.as_ref(), &draft.draft_ref, false, epoch)?;
    let snapshot = serde_json::to_string(&draft.snapshot).map_err(|_| invalid_record())?;
    let now = clock()?;
    tx.execute(
        "UPDATE issue_submission_drafts SET snapshot=NULL, digest=NULL, created_at_ns=NULL
         WHERE producer=?1 AND principal_method=?2 AND principal_subject=?3 AND project_scope=?4
           AND snapshot IS NOT NULL AND created_at_ns<=?5",
        params![
            draft.producer,
            draft.scope.principal_method,
            draft.scope.principal_subject,
            draft.scope.project,
            now.saturating_sub(PREVIEW_TTL_NS)
        ],
    )?;
    tx.execute(
        "UPDATE issue_submission_drafts SET snapshot=NULL, digest=NULL, created_at_ns=NULL
         WHERE producer=?1 AND principal_method=?2 AND principal_subject=?3 AND project_scope=?4
           AND snapshot IS NOT NULL AND problem_key=?5",
        params![
            draft.producer,
            draft.scope.principal_method,
            draft.scope.principal_subject,
            draft.scope.project,
            draft.problem_key
        ],
    )?;
    tx.execute(
        "INSERT INTO issue_submission_drafts (draft_ref, principal_method, principal_subject,
          project_scope, producer, problem_key, digest, snapshot, created_at_ns) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![draft.draft_ref, draft.scope.principal_method, draft.scope.principal_subject,
                draft.scope.project, draft.producer, draft.problem_key, draft.digest, snapshot, now],
    )?;
    tx.execute(
        "UPDATE issue_submission_drafts SET snapshot=NULL, digest=NULL, created_at_ns=NULL
         WHERE creation_order IN (SELECT creation_order FROM issue_submission_drafts
           WHERE producer=?1 AND principal_method=?2 AND principal_subject=?3 AND project_scope=?4
             AND snapshot IS NOT NULL ORDER BY creation_order DESC LIMIT -1 OFFSET ?5)",
        params![
            draft.producer,
            draft.scope.principal_method,
            draft.scope.principal_subject,
            draft.scope.project,
            PREVIEW_LIMIT
        ],
    )?;
    tx.commit()?;
    Ok(SaveDraft::Saved(state))
}

pub(crate) fn claim(conn: &Connection, request: &ClaimRequest) -> Result<Claim, StorageError> {
    claim_with_clock(conn, request, now_ns)
}

fn claim_with_clock(
    conn: &Connection,
    request: &ClaimRequest,
    clock: impl FnOnce() -> Result<i64, StorageError>,
) -> Result<Claim, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let Some(reference) = load_ref(&tx, &request.draft_ref)?.filter(|r| r.scope == request.scope)
    else {
        return Ok(Claim::NotFound);
    };
    let Some(draft) = load_preview(&tx, &reference, &request.draft_ref, clock()?)? else {
        return Ok(Claim::Refused(DraftState::Stale));
    };
    if request.digest != draft.digest
        || !draft.snapshot.binding.current(
            &tx,
            &draft.producer,
            &request.attempt.epoch,
            request.setup.as_ref(),
        )?
    {
        return Ok(Claim::Refused(DraftState::Stale));
    }
    // Preserve the existing old-epoch send fence. A claimant cannot acquire it.
    tx.execute(
        "UPDATE issue_submissions SET status='unknown' WHERE producer=?1 AND problem_key=?2
         AND status='sending' AND core_epoch<>?3",
        params![draft.producer, draft.problem_key, request.attempt.epoch],
    )?;
    let fence = load_fence(&tx, &reference)?;
    let current = state(
        fence.as_ref(),
        &draft.draft_ref,
        reference.attempted,
        &request.attempt.epoch,
    )?;
    if current != DraftState::Ready {
        tx.commit()?;
        return Ok(Claim::Refused(current));
    }
    tx.execute(
        "INSERT INTO issue_submissions (producer, problem_key, draft_ref, attempt_id, core_epoch, status, repository)
         VALUES (?1,?2,?3,?4,?5,'sending',?6)
         ON CONFLICT(producer, problem_key) DO UPDATE SET draft_ref=excluded.draft_ref,
             attempt_id=excluded.attempt_id, core_epoch=excluded.core_epoch, repository=excluded.repository,
             status='sending', issue_number=NULL, issue_url=NULL, failure=NULL
         WHERE issue_submissions.status='not_sent'",
        params![draft.producer, draft.problem_key, draft.draft_ref, request.attempt.id, request.attempt.epoch, draft.snapshot.repository],
    )?;
    tx.execute(
        "UPDATE issue_submission_drafts SET attempted=1 WHERE draft_ref=?1",
        [&draft.draft_ref],
    )?;
    tx.commit()?;
    Ok(Claim::Acquired)
}

#[path = "issue_submissions/resolve.rs"]
mod resolve;
pub(crate) use resolve::resolve;
pub use resolve::{
    Decision, ResolveCheck, ResolveOutcome, ResolveRejection, ResolveRequest, issue_receipt,
};

pub(crate) fn finish(conn: &Connection, request: &FinishRequest) -> Result<bool, StorageError> {
    let (status, number, url, failure) = match &request.result {
        Finish::Sent {
            issue_number,
            issue_url,
        } if *issue_number > 0 => (
            "sent",
            Some(issue_number.to_string()),
            Some(issue_url.as_str()),
            None,
        ),
        Finish::NotSent(reason) => ("not_sent", None, None, Some(reason.as_str())),
        Finish::Unknown => ("unknown", None, None, None),
        Finish::Sent { .. } => return Err(invalid_record()),
    };
    Ok(conn.execute(
        "UPDATE issue_submissions SET status=?5, issue_number=?6, issue_url=?7, failure=?8
         WHERE producer=?1 AND problem_key=?2 AND attempt_id=?3 AND core_epoch=?4 AND status='sending'",
        params![request.producer, request.problem_key, request.attempt.id, request.attempt.epoch, status, number, url, failure],
    )? == 1)
}

#[cfg(test)]
#[path = "issue_submissions/manual_tests.rs"]
mod manual_tests;
#[cfg(test)]
#[path = "issue_submissions/setup_tests.rs"]
mod setup_tests;
#[cfg(test)]
mod tests;
