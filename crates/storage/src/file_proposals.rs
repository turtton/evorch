//! Proposed edits to instruction files (a skill's `SKILL.md`, an `AGENTS.md`) and observations
//! about one, found by an independent review of a learning job.
//!
//! A row exists only because the reviewer approved it, and a row never touches a file: a
//! person confirms a [`FileProposalKind::FileEdit`] and then the host writes the file. An
//! [`FileProposalKind::Advisory`] has no edits at all; it can only be read and closed.
//!
//! `base_hash` is the digest of every byte of the file the proposal was read from. It is what
//! a confirmation is checked against, and what an automatic review compares a closed
//! proposal with before it looks at the file again.

use crate::learning_jobs::attempts::json_error;
use crate::{Database, StorageError};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_EDITS: usize = 16;
pub const MAX_EDIT_TEXT_BYTES: usize = 8 * 1024;
pub const MAX_PATH_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileScope {
    Project,
    User,
}

impl FileScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }
    fn parse(text: &str) -> Result<Self, StorageError> {
        match text {
            "project" => Ok(Self::Project),
            "user" => Ok(Self::User),
            other => Err(corrupt(format!("unknown file scope {other}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    AgentsMd,
    Skill,
}

impl FileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentsMd => "agents_md",
            Self::Skill => "skill",
        }
    }
    fn parse(text: &str) -> Result<Self, StorageError> {
        match text {
            "agents_md" => Ok(Self::AgentsMd),
            "skill" => Ok(Self::Skill),
            other => Err(corrupt(format!("unknown file kind {other}"))),
        }
    }
}

/// The one file a proposal is about, as resolved when the job was admitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTarget {
    pub scope: FileScope,
    pub kind: FileKind,
    /// Stable name of the file inside its scope (`AGENTS.md`, `skill:<name>`); what a later
    /// automatic review recognizes the file by.
    pub key: String,
    /// What a person sees: `AGENTS.md`, `skill release-notes`.
    pub label: String,
    /// The canonical path read when the job was admitted. A confirmation resolves the target
    /// again and refuses when it is not this file.
    pub path: String,
}

/// One replaced byte range of the file as it was read. An insertion has `start == end`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEditRange {
    pub start: usize,
    pub end: usize,
    /// The exact original bytes of `start..end`, for the preview and as a second check.
    pub original: String,
    /// What the range becomes. Empty is a deletion.
    pub text: String,
}

/// What a proposal changes. `after_hash` is set for a file edit only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileProposalDraft {
    pub target: FileTarget,
    pub base_hash: String,
    pub after_hash: Option<String>,
    pub edits: Vec<FileEditRange>,
    pub evidence: Vec<String>,
}

impl FileProposalDraft {
    /// Shape rules that need no file: ordered, disjoint ranges, bounded text, hashes.
    pub fn well_formed(&self, advisory: bool) -> bool {
        if !is_hash(&self.base_hash)
            || self.target.key.is_empty()
            || self.target.label.is_empty()
            || self.target.path.is_empty()
            || self.target.path.len() > MAX_PATH_BYTES
            || self.edits.len() > MAX_EDITS
        {
            return false;
        }
        if advisory {
            return self.edits.is_empty() && self.after_hash.is_none();
        }
        if self.edits.is_empty() || !self.after_hash.as_deref().is_some_and(is_hash) {
            return false;
        }
        let mut cursor = 0;
        self.edits.iter().all(|edit| {
            let ordered = edit.start >= cursor && edit.end >= edit.start;
            cursor = edit.end;
            ordered
                && edit.original.len() == edit.end - edit.start
                && edit.text.len() <= MAX_EDIT_TEXT_BYTES
                && !(edit.original.is_empty() && edit.text.is_empty())
                && edit.original != edit.text
        })
    }
}

/// `content` with every range of `edits` replaced. `None` when a range does not lie on the
/// bytes it names, so a stale or forged edit never produces a file.
pub fn apply_edits(content: &str, edits: &[FileEditRange]) -> Option<String> {
    let mut out = String::with_capacity(content.len());
    let mut cursor = 0;
    for edit in edits {
        if edit.start < cursor
            || edit.end < edit.start
            || content.get(edit.start..edit.end)? != edit.original
        {
            return None;
        }
        out.push_str(content.get(cursor..edit.start)?);
        out.push_str(&edit.text);
        cursor = edit.end;
    }
    out.push_str(content.get(cursor..)?);
    Some(out)
}

pub fn content_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn is_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileProposalKind {
    FileEdit,
    Advisory,
}

impl FileProposalKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::FileEdit => "file_edit",
            Self::Advisory => "advisory",
        }
    }
    fn parse(text: &str) -> Result<Self, StorageError> {
        match text {
            "file_edit" => Ok(Self::FileEdit),
            "advisory" => Ok(Self::Advisory),
            other => Err(corrupt(format!("unknown proposal kind {other}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileProposalState {
    /// Waiting for a person (an advisory is "open" in this state).
    Pending,
    /// A person confirmed; the host is writing, or stopped before it could say how it ended.
    Applying,
    Applied,
    Dismissed,
    /// The file is no longer what the proposal was made from.
    Stale,
}

impl FileProposalState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Applying => "applying",
            Self::Applied => "applied",
            Self::Dismissed => "dismissed",
            Self::Stale => "stale",
        }
    }
    fn parse(text: &str) -> Result<Self, StorageError> {
        match text {
            "pending" => Ok(Self::Pending),
            "applying" => Ok(Self::Applying),
            "applied" => Ok(Self::Applied),
            "dismissed" => Ok(Self::Dismissed),
            "stale" => Ok(Self::Stale),
            other => Err(corrupt(format!("unknown proposal state {other}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileProposal {
    pub id: String,
    pub project: String,
    pub task_id: String,
    pub kind: FileProposalKind,
    pub state: FileProposalState,
    pub revision: u64,
    /// What a confirmation quotes: it changes with anything a person is shown.
    pub digest: String,
    pub target: FileTarget,
    pub base_hash: String,
    pub after_hash: Option<String>,
    pub edits: Vec<FileEditRange>,
    pub reason: String,
    pub evidence: Vec<String>,
    pub review_rationale: String,
    pub apply_operation_id: Option<String>,
    pub created_at_ns: i64,
    pub updated_at_ns: i64,
}

/// The proposal digest: everything a person decides on.
fn proposal_digest(
    id: &str,
    kind: FileProposalKind,
    draft: &FileProposalDraft,
    reason: &str,
) -> String {
    let body = serde_json::to_string(&(
        id,
        kind,
        &draft.target,
        &draft.base_hash,
        &draft.after_hash,
        &draft.edits,
        reason,
    ))
    .expect("proposal serializes");
    content_hash(body.as_bytes())
}

/// What a file's proposals say about reviewing it again automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetHold {
    pub scope: FileScope,
    pub target_key: String,
    pub state: FileProposalState,
    pub base_hash: String,
}

/// One approved proposal on its way into the table.
pub(crate) struct Published<'a> {
    pub kind: FileProposalKind,
    pub slot: usize,
    pub draft: &'a FileProposalDraft,
    pub reason: &'a str,
    pub review_rationale: &'a str,
}

pub(crate) fn insert_published(
    tx: &Connection,
    job: &crate::learning_jobs::LearningJob,
    published: Published<'_>,
    at_ns: i64,
) -> Result<String, StorageError> {
    let Published {
        kind,
        slot,
        draft,
        reason,
        review_rationale,
    } = published;
    // A short opaque name: the job's own id is longer than a wire id may be.
    let id = format!(
        "fp-{}",
        &content_hash(format!("{}:{}:op{}", job.project, job.task_id, slot).as_bytes())[..32]
    );
    let digest = proposal_digest(&id, kind, draft, reason);
    tx.execute(
        "INSERT INTO improvement_file_proposals(proposal_id,project,task_id,slot,kind,scope,
            target_kind,target_key,target_label,target_path,base_hash,after_hash,edits_json,reason,
            evidence_json,review_rationale,state,digest,created_at_ns,updated_at_ns)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,'pending',?17,?18,?18)",
        params![
            id,
            job.project,
            job.task_id,
            i64::try_from(slot).map_err(|_| StorageError::OutOfRange("slot"))?,
            kind.as_str(),
            draft.target.scope.as_str(),
            draft.target.kind.as_str(),
            draft.target.key,
            draft.target.label,
            draft.target.path,
            draft.base_hash,
            draft.after_hash,
            serde_json::to_string(&draft.edits).map_err(json_error)?,
            reason,
            serde_json::to_string(&draft.evidence).map_err(json_error)?,
            review_rationale,
            digest,
            at_ns
        ],
    )?;
    Ok(id)
}

/// Whether an open proposal already asks for exactly this change to this file.
pub(crate) fn identical_open(
    tx: &Connection,
    project: &str,
    kind: FileProposalKind,
    draft: &FileProposalDraft,
) -> Result<bool, StorageError> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM improvement_file_proposals
          WHERE project=?1 AND kind=?2 AND scope=?3 AND target_key=?4 AND base_hash=?5
            AND state IN ('pending','applying')
            AND (after_hash IS ?6) AND edits_json=?7)",
        params![
            project,
            kind.as_str(),
            draft.target.scope.as_str(),
            draft.target.key,
            draft.base_hash,
            draft.after_hash,
            serde_json::to_string(&draft.edits).map_err(json_error)?
        ],
        |row| row.get::<_, bool>(0),
    )?)
}

const COLUMNS: &str = "proposal_id,project,task_id,kind,state,revision,digest,scope,target_kind,
    target_key,target_label,target_path,base_hash,after_hash,edits_json,reason,evidence_json,
    review_rationale,apply_operation_id,created_at_ns,updated_at_ns";

fn row(row: &Row<'_>) -> rusqlite::Result<Result<FileProposal, StorageError>> {
    let kind: String = row.get(3)?;
    let state: String = row.get(4)?;
    let scope: String = row.get(7)?;
    let target_kind: String = row.get(8)?;
    let edits: String = row.get(14)?;
    let evidence: String = row.get(16)?;
    let revision: i64 = row.get(5)?;
    let proposal = (|| {
        Ok(FileProposal {
            id: row.get(0)?,
            project: row.get(1)?,
            task_id: row.get(2)?,
            kind: FileProposalKind::parse(&kind)?,
            state: FileProposalState::parse(&state)?,
            revision: u64::try_from(revision).map_err(|_| StorageError::OutOfRange("revision"))?,
            digest: row.get(6)?,
            target: FileTarget {
                scope: FileScope::parse(&scope)?,
                kind: FileKind::parse(&target_kind)?,
                key: row.get(9)?,
                label: row.get(10)?,
                path: row.get(11)?,
            },
            base_hash: row.get(12)?,
            after_hash: row.get(13)?,
            edits: serde_json::from_str(&edits).map_err(json_error)?,
            reason: row.get(15)?,
            evidence: serde_json::from_str(&evidence).map_err(json_error)?,
            review_rationale: row.get(17)?,
            apply_operation_id: row.get(18)?,
            created_at_ns: row.get(19)?,
            updated_at_ns: row.get(20)?,
        })
    })();
    Ok(proposal)
}

impl Database {
    /// A project's proposals, newest first. A row that cannot be read is skipped with a
    /// warning, never failing the others.
    pub fn file_proposals(
        &self,
        project: &str,
        limit: usize,
    ) -> Result<Vec<FileProposal>, StorageError> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM improvement_file_proposals WHERE project=?1
             ORDER BY created_at_ns DESC, slot ASC LIMIT ?2"
        ))?;
        let rows = statement.query_map(
            params![project, i64::try_from(limit).unwrap_or(i64::MAX)],
            row,
        )?;
        let mut proposals = Vec::new();
        for item in rows {
            match item? {
                Ok(proposal) => proposals.push(proposal),
                Err(error) => tracing::warn!(%error, "file proposal skipped: it cannot be read"),
            }
        }
        Ok(proposals)
    }

    /// Every proposal whose application was begun and not finished, whatever its project:
    /// what a restart has to account for.
    pub fn applying_file_proposals(&self) -> Result<Vec<FileProposal>, StorageError> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM improvement_file_proposals WHERE state='applying'"
        ))?;
        let rows = statement.query_map([], row)?;
        let mut proposals = Vec::new();
        for item in rows {
            match item? {
                Ok(proposal) => proposals.push(proposal),
                Err(error) => tracing::warn!(%error, "file proposal skipped: it cannot be read"),
            }
        }
        Ok(proposals)
    }

    /// How many proposals the job `task_id` published for `project`.
    pub fn file_proposals_of_task(
        &self,
        project: &str,
        task_id: &str,
    ) -> Result<usize, StorageError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM improvement_file_proposals WHERE project=?1 AND task_id=?2",
            params![project, task_id],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    pub fn file_proposal(
        &self,
        project: &str,
        id: &str,
    ) -> Result<Option<FileProposal>, StorageError> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM improvement_file_proposals
                     WHERE project=?1 AND proposal_id=?2"
                ),
                params![project, id],
                row,
            )
            .optional()?
            .transpose()
    }

    /// The files of `project` an automatic review must leave alone: the proposals still open
    /// and the ones a person closed. Whether a closed one still holds is the caller's
    /// comparison of `base_hash` with the file.
    pub fn file_target_holds(&self, project: &str) -> Result<Vec<TargetHold>, StorageError> {
        let mut statement = self.conn.prepare(
            "SELECT scope,target_key,state,base_hash FROM improvement_file_proposals
             WHERE project=?1 AND state IN ('pending','applying','dismissed')",
        )?;
        let rows = statement.query_map([project], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|item| {
            let (scope, target_key, state, base_hash) = item?;
            Ok(TargetHold {
                scope: FileScope::parse(&scope)?,
                target_key,
                state: FileProposalState::parse(&state)?,
                base_hash,
            })
        })
        .collect()
    }
}

/// Changes a person's decision makes to a proposal.
#[derive(Debug, Clone)]
pub enum Write {
    /// Close a pending proposal or advisory without touching any file.
    Dismiss {
        project: String,
        id: String,
        expected_digest: String,
    },
    /// A person confirmed a pending file edit: record the receipt before any byte is written.
    BeginApply {
        project: String,
        id: String,
        expected_digest: String,
        operation_id: String,
    },
    /// The host's account of an apply it began.
    FinishApply {
        project: String,
        id: String,
        operation_id: String,
        result: ApplyResult,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyResult {
    /// The result is on disk, as previewed.
    Applied,
    /// The file was not what the proposal was made from; nothing was written.
    Stale,
    /// Nothing was written and the file is as it was; the person may confirm again.
    NotWritten,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written {
    /// The change happened now; the proposal as it now stands.
    Changed(Box<FileProposal>),
    /// The same operation id already did it.
    AlreadyDone(Box<FileProposal>),
    /// Refused; the proposal as it stands, if there is one.
    Refused(Refusal),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    NotFound,
    /// The digest the person confirmed is not the proposal's.
    DigestMismatch,
    /// The proposal is not in a state this change applies to.
    WrongState(FileProposalState),
    /// An advisory has nothing to apply.
    NotAnEdit,
    /// Another proposal of the same file is being applied.
    TargetBusy,
}

pub(crate) fn write(conn: &Connection, write: Write, at_ns: i64) -> Result<Written, StorageError> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let written = write_in(&tx, write, at_ns)?;
    tx.commit()?;
    Ok(written)
}

fn load(tx: &Connection, project: &str, id: &str) -> Result<Option<FileProposal>, StorageError> {
    tx.query_row(
        &format!(
            "SELECT {COLUMNS} FROM improvement_file_proposals WHERE project=?1 AND proposal_id=?2"
        ),
        params![project, id],
        row,
    )
    .optional()?
    .transpose()
}

fn set_state(
    tx: &Connection,
    id: &str,
    state: FileProposalState,
    operation: Option<&str>,
    at_ns: i64,
) -> Result<(), StorageError> {
    tx.execute(
        "UPDATE improvement_file_proposals SET state=?2, revision=revision+1, updated_at_ns=?4,
            apply_operation_id=COALESCE(?3, apply_operation_id) WHERE proposal_id=?1",
        params![id, state.as_str(), operation, at_ns],
    )?;
    Ok(())
}

fn write_in(tx: &Connection, write: Write, at_ns: i64) -> Result<Written, StorageError> {
    use FileProposalState as S;
    match write {
        Write::Dismiss {
            project,
            id,
            expected_digest,
        } => {
            let Some(proposal) = load(tx, &project, &id)? else {
                return Ok(Written::Refused(Refusal::NotFound));
            };
            if proposal.state == S::Dismissed {
                return Ok(Written::AlreadyDone(Box::new(proposal)));
            }
            if proposal.digest != expected_digest {
                return Ok(Written::Refused(Refusal::DigestMismatch));
            }
            // A stale edit may be closed too: closing is how a person sets it down.
            if !matches!(proposal.state, S::Pending | S::Stale) {
                return Ok(Written::Refused(Refusal::WrongState(proposal.state)));
            }
            set_state(tx, &id, S::Dismissed, None, at_ns)?;
            Ok(changed(tx, &project, &id)?)
        }
        Write::BeginApply {
            project,
            id,
            expected_digest,
            operation_id,
        } => {
            let Some(proposal) = load(tx, &project, &id)? else {
                return Ok(Written::Refused(Refusal::NotFound));
            };
            if proposal.apply_operation_id.as_deref() == Some(&operation_id)
                && matches!(proposal.state, S::Applying | S::Applied)
            {
                return Ok(Written::AlreadyDone(Box::new(proposal)));
            }
            if proposal.kind != FileProposalKind::FileEdit {
                return Ok(Written::Refused(Refusal::NotAnEdit));
            }
            if proposal.digest != expected_digest {
                return Ok(Written::Refused(Refusal::DigestMismatch));
            }
            if proposal.state != S::Pending {
                return Ok(Written::Refused(Refusal::WrongState(proposal.state)));
            }
            let busy = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM improvement_file_proposals
                  WHERE project=?1 AND scope=?2 AND target_key=?3 AND state='applying')",
                params![project, proposal.target.scope.as_str(), proposal.target.key],
                |r| r.get::<_, bool>(0),
            )?;
            if busy {
                return Ok(Written::Refused(Refusal::TargetBusy));
            }
            set_state(tx, &id, S::Applying, Some(&operation_id), at_ns)?;
            Ok(changed(tx, &project, &id)?)
        }
        Write::FinishApply {
            project,
            id,
            operation_id,
            result,
        } => {
            let Some(proposal) = load(tx, &project, &id)? else {
                return Ok(Written::Refused(Refusal::NotFound));
            };
            if proposal.apply_operation_id.as_deref() != Some(&operation_id) {
                return Ok(Written::Refused(Refusal::DigestMismatch));
            }
            if proposal.state != S::Applying {
                return Ok(Written::AlreadyDone(Box::new(proposal)));
            }
            let state = match result {
                ApplyResult::Applied => S::Applied,
                ApplyResult::Stale => S::Stale,
                ApplyResult::NotWritten => S::Pending,
            };
            set_state(tx, &id, state, None, at_ns)?;
            if state == S::Applied {
                // Every other proposal made from the file as it was no longer applies.
                tx.execute(
                    "UPDATE improvement_file_proposals SET state='stale', revision=revision+1,
                        updated_at_ns=?5
                     WHERE project=?1 AND scope=?2 AND target_key=?3 AND proposal_id<>?4
                       AND state='pending' AND base_hash=?6",
                    params![
                        project,
                        proposal.target.scope.as_str(),
                        proposal.target.key,
                        id,
                        at_ns,
                        proposal.base_hash
                    ],
                )?;
            }
            Ok(changed(tx, &project, &id)?)
        }
    }
}

fn changed(tx: &Connection, project: &str, id: &str) -> Result<Written, StorageError> {
    load(tx, project, id)?
        .map(|proposal| Written::Changed(Box::new(proposal)))
        .ok_or_else(|| corrupt("file proposal vanished inside its transaction".into()))
}

fn corrupt(message: String) -> StorageError {
    StorageError::Serialization(message)
}

#[cfg(test)]
mod tests;
