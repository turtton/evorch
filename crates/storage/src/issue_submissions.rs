//! Local issue previews and a global durable send fence. No external effects
//! execute inside these transactions. Storage callers supply preprocessed text
//! and never pass the raw observation payload to this ledger.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{
    Database, StorageError,
    improvement::{ImprovementObservation, ImprovementStatus, improvement_observation_in},
};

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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftSnapshot {
    pub binding: CandidateBinding,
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
}

pub struct FinishRequest {
    pub producer: String,
    pub problem_key: String,
    pub attempt: Attempt,
    pub result: Finish,
}

impl Database {
    pub fn issue_submission(
        &self,
        scope: &IssueScope,
        draft_ref: &str,
        epoch: &str,
    ) -> Result<Option<(DraftRecord, DraftState)>, StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        load(&tx, scope, draft_ref)?
            .map(|(draft, attempted)| {
                let state = state(&tx, &draft, attempted, epoch)?;
                Ok((draft, state))
            })
            .transpose()
    }
}

fn invalid_record() -> StorageError {
    StorageError::Serialization("invalid stored issue submission".into())
}

fn load(
    conn: &Connection,
    scope: &IssueScope,
    draft_ref: &str,
) -> Result<Option<(DraftRecord, bool)>, StorageError> {
    let row = conn
        .query_row(
            "SELECT producer, problem_key, digest, snapshot, attempted FROM issue_submission_drafts
         WHERE draft_ref=?1 AND principal_method=?2 AND principal_subject=?3 AND project_scope=?4",
            params![
                draft_ref,
                scope.principal_method,
                scope.principal_subject,
                scope.project
            ],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, String>(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    row.map(|(producer, problem_key, digest, snapshot, attempted)| {
        let snapshot = serde_json::from_str(&snapshot).map_err(|_| invalid_record())?;
        Ok((
            DraftRecord {
                draft_ref: draft_ref.into(),
                scope: scope.clone(),
                producer,
                problem_key,
                digest,
                snapshot,
            },
            attempted,
        ))
    })
    .transpose()
}

fn state(
    conn: &Connection,
    draft: &DraftRecord,
    attempted: bool,
    epoch: &str,
) -> Result<DraftState, StorageError> {
    let row = conn
        .query_row(
            "SELECT status, draft_ref, core_epoch, repository, issue_number, issue_url, failure, attempt_id
         FROM issue_submissions WHERE producer=?1 AND problem_key=?2",
            params![draft.producer, draft.problem_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, String>(7)?,
                ))
            },
        )
        .optional()?;
    let empty = if attempted {
        DraftState::Stale
    } else {
        DraftState::Ready
    };
    let Some((status, sent_draft, owner_epoch, repository, number, url, failure, attempt_id)) = row
    else {
        return Ok(empty);
    };
    let own = sent_draft == draft.draft_ref;
    Ok(match status.as_str() {
        "sending" if owner_epoch == epoch => DraftState::Sending { attempt_id },
        "sending" | "unknown" => DraftState::Unknown,
        "not_sent" if own => DraftState::NotSent(NotSentReason::parse(failure.as_deref())?),
        "not_sent" => empty,
        "sent" => {
            let receipt = Receipt {
                repository,
                issue_number: number
                    .and_then(|s| s.parse().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(invalid_record)?,
                issue_url: url.ok_or_else(invalid_record)?,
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
) -> Result<DraftState, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if !draft.snapshot.binding.current(&tx)? {
        return Ok(DraftState::Stale);
    }
    let state = state(&tx, draft, false, epoch)?;
    let snapshot = serde_json::to_string(&draft.snapshot).map_err(|_| invalid_record())?;
    tx.execute(
        "INSERT INTO issue_submission_drafts (draft_ref, principal_method, principal_subject,
          project_scope, producer, problem_key, digest, snapshot) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            draft.draft_ref,
            draft.scope.principal_method,
            draft.scope.principal_subject,
            draft.scope.project,
            draft.producer,
            draft.problem_key,
            draft.digest,
            snapshot
        ],
    )?;
    tx.commit()?;
    Ok(state)
}

pub(crate) fn claim(conn: &Connection, request: &ClaimRequest) -> Result<Claim, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let Some((draft, attempted)) = load(&tx, &request.scope, &request.draft_ref)? else {
        return Ok(Claim::NotFound);
    };
    if request.digest != draft.digest || !draft.snapshot.binding.current(&tx)? {
        return Ok(Claim::Refused(DraftState::Stale));
    }
    // Old in-flight work is not permission to create a new issue. Convert it
    // to a permanent fence when a subsequent claimant encounters the row.
    tx.execute(
        "UPDATE issue_submissions SET status='unknown' WHERE producer=?1 AND problem_key=?2
         AND status='sending' AND core_epoch<>?3",
        params![draft.producer, draft.problem_key, request.attempt.epoch],
    )?;
    let state = state(&tx, &draft, attempted, &request.attempt.epoch)?;
    if state != DraftState::Ready {
        tx.commit()?;
        return Ok(Claim::Refused(state));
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
mod tests;
