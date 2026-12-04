use super::*;
use crate::memory::{Lesson, MemoryStatus};
use crate::repo::memory::{Mutation, apply};
use serde::{Deserialize, Serialize};

/// Admission records this limit; cancellations consume a start and never reset it.
pub const MAX_LEARNING_ATTEMPTS: u32 = 3;

/// Exact readback identity. Never replace this with a fresh key after an unknown ACK.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearningAttemptKey {
    pub task_id: String,
    pub owner: String,
    pub attempt: u32,
    pub generation: u64,
    pub revision: u64,
    pub state: LearningJobState,
}

impl LearningJob {
    pub fn key(&self) -> LearningAttemptKey {
        LearningAttemptKey {
            task_id: self.task_id.clone(),
            owner: self.origin.instance.clone(),
            attempt: self.attempt,
            generation: self.generation,
            revision: self.revision,
            state: self.state,
        }
    }
}

/// Bounded reason codes, never provider errors or conversation text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LearningEndReason {
    AttemptLimit,
    UnconfirmedWrite,
    OriginDied,
    NoResumeAuthority,
    PipelineFailed,
    ProducerClosed,
    EvidenceUnavailable,
}

impl LearningEndReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AttemptLimit => "attempt_limit",
            Self::UnconfirmedWrite => "unconfirmed_write",
            Self::OriginDied => "origin_died",
            Self::NoResumeAuthority => "no_resume_authority",
            Self::PipelineFailed => "pipeline_failed",
            Self::ProducerClosed => "producer_closed",
            Self::EvidenceUnavailable => "evidence_unavailable",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearningReviewDecision {
    pub status: MemoryStatus,
    pub rationale: String,
}

/// What a reviewed operation does to the lessons in use. `Add` is the extraction batch itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LessonOperationKind {
    Retire,
    Replace,
    Merge,
    /// A paragraph-level edit to one instruction file; a person confirms it before any write.
    FileEdit,
    /// An observation about one instruction file, with no edit and nothing to apply.
    Advisory,
}

/// A lesson an operation consumes, at the revision the extractor read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonSourceRef {
    pub id: String,
    pub revision: u64,
}

/// A typed change to promoted lessons. `replacement` is the one new lesson of a Replace or
/// Merge (its id is `{project}:{task}:op{n}` for the n-th operation); a Retire has none.
/// `reason` is the audit text, never lesson content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonOperation {
    pub kind: LessonOperationKind,
    pub sources: Vec<LessonSourceRef>,
    pub replacement: Option<Lesson>,
    pub reason: String,
    /// What a `FileEdit` or `Advisory` is about. Lesson operations have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<crate::file_proposals::FileProposalDraft>,
}

/// What publication did with one operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationOutcome {
    Applied,
    /// A source changed after the extractor read it, so only this operation was not applied.
    Stale {
        reason: String,
    },
    /// The reviewer did not approve it.
    NotApproved,
}

/// The audit record of one operation: what was proposed, the review rationale and the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationAudit {
    pub operation: LessonOperation,
    pub review_rationale: String,
    pub outcome: OperationOutcome,
}

#[derive(Debug, Clone)]
pub enum LearningAttemptChange {
    Start,
    BindRun {
        run: String,
        review: bool,
    },
    /// Only the complete, validated extraction batch is durable.
    ExtractionReady(Vec<Lesson>),
    /// The typed operations of the same extraction, staged beside its lessons. Reviewed and
    /// published with them; a failed job never publishes any of them.
    StageOperations(Vec<LessonOperation>),
    ReviewReady(Vec<LearningReviewDecision>),
    Publish,
    Fail(LearningEndReason),
    Interrupt {
        suspension_id: String,
    },
    /// Authority and old-task completion are checked by the caller (4b).
    Requeue {
        suspension_id: String,
        to: LearningOrigin,
    },
    Abandon(LearningEndReason),
}

#[derive(Debug, Clone)]
pub struct LearningAttemptWrite {
    pub key: LearningAttemptKey,
    pub change: LearningAttemptChange,
}

pub(super) fn write(
    conn: &Connection,
    command: LearningAttemptWrite,
    at_ns: i64,
) -> Result<bool, StorageError> {
    in_transaction(conn, |tx| apply_in_transaction(tx, command, at_ns))
}

/// Same fenced operation and receipt, inside the caller's existing writer transaction.
pub(crate) fn apply_in_transaction(
    tx: &Connection,
    command: LearningAttemptWrite,
    at_ns: i64,
) -> Result<bool, StorageError> {
    let receipt = command_hash(&command.key, &command.change);
    let job = tx
        .query_row(
            &format!("SELECT {JOB_COLUMNS} FROM learning_jobs WHERE task_id=?1"),
            [&command.key.task_id],
            job_row,
        )
        .optional()?
        .transpose()?;
    let Some(job) = job else { return Ok(false) };
    if job.key() != command.key || job.state.is_terminal() {
        return Ok(false);
    }
    let id = &job.task_id;
    use LearningAttemptChange as C;
    use LearningJobState as S;
    match command.change {
        C::Start if job.state == S::Pending => {
            if job.attempt >= job.max_attempts {
                terminal(tx, &job, LearningEndReason::AttemptLimit, false, at_ns)?;
            } else {
                tx.execute(
                    "UPDATE learning_jobs SET state='Started', attempt=attempt+1,
                     generation=generation+1, started_at_ns=?2, suspension_id=NULL,
                     extraction_run=NULL, review_run=NULL, revision=revision+1 WHERE task_id=?1",
                    params![id, at_ns],
                )?;
            }
        }
        C::BindRun { run, review } if job.state == S::Started => {
            let field = if review {
                "review_run"
            } else {
                "extraction_run"
            };
            if run.is_empty()
                || run.len() > 256
                || if review {
                    job.review_run.is_some()
                } else {
                    job.extraction_run.is_some()
                }
            {
                return Ok(false);
            }
            tx.execute(
                &format!(
                    "UPDATE learning_jobs SET {field}=?2, revision=revision+1 WHERE task_id=?1"
                ),
                params![id, run],
            )?;
        }
        C::ExtractionReady(lessons) if job.state == S::Started => {
            if lessons.len() > 8 || job.extraction_run.is_none() {
                return Ok(false);
            }
            for (slot, lesson) in lessons.iter().enumerate() {
                // Public identity is independent of either internal RunId.
                if lesson.id != format!("{}:{}:{}", job.project, id, slot + 1)
                    || lesson.task_id != *id
                    || lesson.project != job.project
                {
                    return Err(corrupt("invalid learning publication identity".into()));
                }
            }
            if tx.execute(
                "INSERT INTO learning_job_staging(task_id,lessons_json) VALUES(?1,?2)
                 ON CONFLICT(task_id) DO NOTHING",
                params![id, serde_json::to_string(&lessons).map_err(json_error)?],
            )? == 0
            {
                return Ok(false);
            }
            bump(tx, id)?;
        }
        C::StageOperations(operations) if job.state == S::Started => {
            let Some(batch) = staging(tx, id)? else {
                return Ok(false);
            };
            if batch.reviews.is_some()
                || batch.operations.is_some()
                || job.extraction_run.is_none()
                || !operations_well_formed(&operations, &job, batch.lessons.len())
            {
                return Ok(false);
            }
            tx.execute(
                "UPDATE learning_job_staging SET operations_json=?2 WHERE task_id=?1",
                params![id, serde_json::to_string(&operations).map_err(json_error)?],
            )?;
            bump(tx, id)?;
        }
        C::ReviewReady(reviews) if job.state == S::Started => {
            let Some(batch) = staging(tx, id)? else {
                return Ok(false);
            };
            let (lessons, previous) = (&batch.lessons, &batch.reviews);
            let staged = lessons.len() + batch.operations.as_deref().map_or(0, <[_]>::len);
            if previous.is_some()
                || job.review_run.is_none()
                || reviews.len() != staged
                || reviews.iter().any(|r| {
                    !matches!(
                        r.status,
                        MemoryStatus::Candidate | MemoryStatus::Promoted | MemoryStatus::Rejected
                    ) || r.rationale.len() > 1_000
                })
            {
                return Ok(false);
            }
            tx.execute(
                "UPDATE learning_job_staging SET reviews_json=?2 WHERE task_id=?1",
                params![id, serde_json::to_string(&reviews).map_err(json_error)?],
            )?;
            bump(tx, id)?;
        }
        C::Publish if job.state == S::Started => {
            let Some(batch) = staging(tx, id)? else {
                return Ok(false);
            };
            let operations = batch.operations.unwrap_or_default();
            // A genuinely empty extraction is complete without a reviewer.
            if (!batch.lessons.is_empty() || !operations.is_empty()) && batch.reviews.is_none() {
                return Ok(false);
            }
            let reviews = batch.reviews.unwrap_or_default();
            let (adds, for_operations) = reviews.split_at(batch.lessons.len().min(reviews.len()));
            // Guard/validation failures roll back the entire batch, including promotes.
            // The caller then uses Fail, which falls back to no-publication cleanup.
            publish_batch(tx, &batch.lessons, Some(adds))?;
            let audit = publish_operations(tx, &job, &operations, for_operations, at_ns)?;
            finish(
                tx,
                &job,
                "Finished",
                "Reviewed",
                None,
                Some(&reviews),
                (!audit.is_empty()).then_some(audit.as_slice()),
                at_ns,
            )?;
        }
        C::Fail(reason) if job.state == S::Started => {
            terminal(tx, &job, reason, true, at_ns)?;
        }
        C::Interrupt { suspension_id } if job.state == S::Started => {
            if suspension_id.is_empty() || suspension_id.len() > 256 {
                return Ok(false);
            }
            tx.execute(
                "UPDATE learning_jobs SET state='Interrupted', generation=generation+1,
                 suspension_id=?2, revision=revision+1 WHERE task_id=?1",
                params![id, suspension_id],
            )?;
            tx.execute("DELETE FROM learning_job_staging WHERE task_id=?1", [id])?;
        }
        C::Requeue { suspension_id, to } if job.state == S::Interrupted => {
            if job.suspension_id.as_deref() != Some(&suspension_id)
                || job.origin.kind != LearningOriginKind::Core
                || to.kind != LearningOriginKind::Core
                || to.config_identity.is_none()
                || job.origin.config_identity != to.config_identity
            {
                return Ok(false);
            }
            if job.attempt >= job.max_attempts {
                terminal(tx, &job, LearningEndReason::AttemptLimit, false, at_ns)?;
            } else {
                tx.execute(
                    "UPDATE learning_jobs SET state='Pending', origin_instance=?2,
                     origin_pid=?3, origin_start_ticks=?4, origin_boot_id=?5, origin_pid_ns=?6,
                     suspension_id=NULL, revision=revision+1 WHERE task_id=?1",
                    params![
                        id,
                        to.instance,
                        to.pid,
                        to.start_ticks,
                        to.boot_id,
                        to.pid_ns
                    ],
                )?;
            }
        }
        C::Abandon(reason) => terminal(
            tx,
            &job,
            reason,
            job.state == S::Started && reason == LearningEndReason::OriginDied,
            at_ns,
        )?,
        _ => return Ok(false),
    }
    let next = tx
        .query_row(
            &format!("SELECT {JOB_COLUMNS} FROM learning_jobs WHERE task_id=?1"),
            [id],
            job_row,
        )??
        .key();
    tx.execute(
        "INSERT INTO learning_attempt_receipts(task_id,revision,command_hash,result_key_json) VALUES(?1,?2,?3,?4)",
        params![id, command.key.revision, receipt, serde_json::to_string(&next).map_err(json_error)?],
    )?;
    Ok(true)
}

fn bump(tx: &Connection, id: &str) -> Result<(), StorageError> {
    tx.execute(
        "UPDATE learning_jobs SET revision=revision+1 WHERE task_id=?1",
        [id],
    )?;
    Ok(())
}

/// What a job staged: the extraction's lessons, the typed operations beside them and the
/// review decisions (lessons first, then operations, in staging order).
struct Staged {
    lessons: Vec<Lesson>,
    reviews: Option<Vec<LearningReviewDecision>>,
    operations: Option<Vec<LessonOperation>>,
}

fn staging(tx: &Connection, id: &str) -> Result<Option<Staged>, StorageError> {
    type Raw = (String, Option<String>, Option<String>);
    let raw: Option<Raw> = tx
        .query_row(
            "SELECT lessons_json,reviews_json,operations_json FROM learning_job_staging WHERE task_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    raw.map(|(lessons, reviews, operations)| {
        Ok(Staged {
            lessons: serde_json::from_str(&lessons).map_err(json_error)?,
            reviews: reviews
                .map(|v| serde_json::from_str(&v))
                .transpose()
                .map_err(json_error)?,
            operations: operations
                .map(|v| serde_json::from_str(&v))
                .transpose()
                .map_err(json_error)?,
        })
    })
    .transpose()
}

/// Shape rules every staged operation must satisfy before it is reviewed. Whether its
/// sources are still current is decided at publication, inside the writer transaction.
fn operations_well_formed(
    operations: &[LessonOperation],
    job: &LearningJob,
    lessons: usize,
) -> bool {
    if operations.is_empty() || lessons + operations.len() > 8 {
        return false;
    }
    let mut consumed = std::collections::BTreeSet::new();
    operations.iter().enumerate().all(|(slot, operation)| {
        let reason_ok = !operation.reason.trim().is_empty() && operation.reason.len() <= 1_000;
        let sources_ok = operation
            .sources
            .iter()
            .all(|source| !source.id.is_empty() && consumed.insert(source.id.clone()));
        let shape_ok = match (operation.kind, &operation.replacement, &operation.file) {
            (LessonOperationKind::Retire, None, None) => operation.sources.len() == 1,
            (LessonOperationKind::Replace, Some(new), None) => {
                operation.sources.len() == 1 && replacement_ok(new, job, slot)
            }
            (LessonOperationKind::Merge, Some(new), None) => {
                operation.sources.len() >= 2 && replacement_ok(new, job, slot)
            }
            (LessonOperationKind::FileEdit | LessonOperationKind::Advisory, None, Some(file)) => {
                operation.sources.is_empty()
                    && file.well_formed(operation.kind == LessonOperationKind::Advisory)
            }
            _ => false,
        };
        reason_ok && sources_ok && shape_ok
    })
}

fn replacement_ok(new: &Lesson, job: &LearningJob, slot: usize) -> bool {
    new.id == format!("{}:{}:op{}", job.project, job.task_id, slot + 1)
        && new.task_id == job.task_id
        && new.project == job.project
        && new.scope != crate::memory::LessonScope::Harness
}

/// Applies each approved operation, so a source that changed after the extractor read it makes
/// only that operation stale (its stale check precedes every write). Anything else that goes
/// wrong, including a secret in any text this publication would store, is an error, which
/// fails the whole publication exactly as it does for the lessons.
///
/// The audit keeps a replacement body only for an operation that was applied: a rejected or
/// stale one stores its reason and the reviewer's rationale, never the body it proposed.
fn publish_operations(
    tx: &Connection,
    job: &LearningJob,
    operations: &[LessonOperation],
    reviews: &[LearningReviewDecision],
    at_ns: i64,
) -> Result<Vec<OperationAudit>, StorageError> {
    let mut audit = Vec::with_capacity(operations.len());
    for (index, (operation, review)) in operations.iter().zip(reviews).enumerate() {
        check_operation_text(operation, review)?;
        let outcome = if review.status != MemoryStatus::Promoted {
            OperationOutcome::NotApproved
        } else if let Some(reason) = stale_reason(tx, job, operation)? {
            OperationOutcome::Stale { reason }
        } else if let Some(file) = &operation.file {
            // Only here, approved and current, does a person get to see it.
            let kind = if operation.kind == LessonOperationKind::Advisory {
                crate::file_proposals::FileProposalKind::Advisory
            } else {
                crate::file_proposals::FileProposalKind::FileEdit
            };
            crate::file_proposals::insert_published(
                tx,
                job,
                crate::file_proposals::Published {
                    kind,
                    slot: index + 1,
                    draft: file,
                    reason: &operation.reason,
                    review_rationale: &review.rationale,
                },
                at_ns,
            )?;
            OperationOutcome::Applied
        } else {
            if let Some(new) = &operation.replacement {
                if tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM memory_entries WHERE id=?1)",
                    [&new.id],
                    |r| r.get::<_, bool>(0),
                )? {
                    return Err(corrupt("learning lesson identity already published".into()));
                }
                apply(tx, &Mutation::Candidate(new.clone()))?;
                apply(
                    tx,
                    &Mutation::Validate {
                        id: new.id.clone(),
                        evidence: new.evidence.clone(),
                    },
                )?;
                apply(tx, &Mutation::Promote(new.id.clone()))?;
            }
            for source in &operation.sources {
                apply(tx, &Mutation::Retire(source.id.clone()))?;
            }
            OperationOutcome::Applied
        };
        let kept = if outcome == OperationOutcome::Applied {
            operation.clone()
        } else {
            LessonOperation {
                replacement: None,
                file: None,
                ..operation.clone()
            }
        };
        audit.push(OperationAudit {
            operation: kept,
            review_rationale: review.rationale.clone(),
            outcome,
        });
    }
    Ok(audit)
}

/// Every text this publication would store for an operation, whatever its verdict, goes through
/// the guard the lessons use: the reviewer's free text, the reason, the source ids and the whole
/// replacement.
fn check_operation_text(
    operation: &LessonOperation,
    review: &LearningReviewDecision,
) -> Result<(), StorageError> {
    let guard = crate::entity::SecretGuard::from_env();
    guard.check_text("memory", "review", &review.rationale)?;
    guard.check_text("memory", "operation", &operation.reason)?;
    for source in &operation.sources {
        guard.check_text("memory", "operation", &source.id)?;
    }
    if let Some(new) = &operation.replacement {
        for text in [
            &new.id,
            &new.project,
            &new.task_id,
            &new.content,
            &new.evidence,
        ] {
            guard.check_text("memory", "lesson", text)?;
        }
    }
    if let Some(file) = &operation.file {
        for text in [&file.target.key, &file.target.label, &file.target.path] {
            guard.check_text("memory", "operation", text)?;
        }
        for edit in &file.edits {
            guard.check_text("memory", "operation", &edit.original)?;
            guard.check_text("memory", "operation", &edit.text)?;
        }
        for reference in &file.evidence {
            guard.check_text("memory", "operation", reference)?;
        }
    }
    Ok(())
}

/// Why an operation can no longer apply, judged against the rows this transaction sees.
fn stale_reason(
    tx: &Connection,
    job: &LearningJob,
    operation: &LessonOperation,
) -> Result<Option<String>, StorageError> {
    if let Some(file) = &operation.file
        && crate::file_proposals::identical_open(
            tx,
            &job.project,
            if operation.kind == LessonOperationKind::Advisory {
                crate::file_proposals::FileProposalKind::Advisory
            } else {
                crate::file_proposals::FileProposalKind::FileEdit
            },
            file,
        )?
    {
        return Ok(Some(
            "an identical proposal for this file is already open".into(),
        ));
    }
    let scope = operation.replacement.as_ref().map(|new| new.scope);
    for source in &operation.sources {
        let Some(entry) = crate::memory::entry_in(tx, &source.id)? else {
            return Ok(Some(format!("{} no longer exists", source.id)));
        };
        if crate::management::memory_revision_in(tx, &source.id)? != source.revision {
            return Ok(Some(format!("{} changed after it was read", source.id)));
        }
        if entry.status != MemoryStatus::Promoted {
            return Ok(Some(format!("{} is no longer promoted", source.id)));
        }
        if entry.favorite {
            return Ok(Some(format!("{} is now a favorite", source.id)));
        }
        let lesson = &entry.lesson;
        let in_reach = match lesson.scope {
            crate::memory::LessonScope::Project => lesson.project == job.project,
            crate::memory::LessonScope::User => true,
            crate::memory::LessonScope::Harness => false,
        };
        if !in_reach || scope.is_some_and(|scope| scope != lesson.scope) {
            return Ok(Some(format!(
                "{} is outside the operation's scope",
                source.id
            )));
        }
    }
    Ok(None)
}

fn publish_batch(
    tx: &Connection,
    lessons: &[Lesson],
    reviews: Option<&[LearningReviewDecision]>,
) -> Result<(), StorageError> {
    for (slot, lesson) in lessons.iter().enumerate() {
        // Do not touch preexisting user favorites or promoted lessons, even on an ID collision.
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_entries WHERE id=?1)",
            [&lesson.id],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(corrupt("learning lesson identity already published".into()));
        }
        apply(tx, &Mutation::Candidate(lesson.clone()))?;
        if let Some(review) = reviews.and_then(|r| r.get(slot)) {
            crate::entity::SecretGuard::from_env().check_text(
                "memory",
                "review",
                &review.rationale,
            )?;
            match review.status {
                MemoryStatus::Promoted => {
                    apply(
                        tx,
                        &Mutation::Validate {
                            id: lesson.id.clone(),
                            evidence: lesson.evidence.clone(),
                        },
                    )?;
                    apply(tx, &Mutation::Promote(lesson.id.clone()))?;
                }
                MemoryStatus::Rejected => apply(tx, &Mutation::Reject(lesson.id.clone()))?,
                _ => {}
            }
        }
    }
    Ok(())
}

fn terminal(
    tx: &Connection,
    job: &LearningJob,
    reason: LearningEndReason,
    candidates: bool,
    at_ns: i64,
) -> Result<(), StorageError> {
    let mut outcome = "None";
    let complete = if candidates {
        match staging(tx, &job.task_id) {
            Ok(batch) => batch,
            Err(StorageError::Serialization(_)) => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    if let Some(Staged { lessons, .. }) = complete {
        // A rejected candidate must not keep sensitive evidence alive forever.
        // A savepoint undoes ALL batch writes, not just the offending lesson.
        tx.execute_batch("SAVEPOINT learning_candidates")?;
        match publish_batch(tx, &lessons, None) {
            Ok(()) => {
                tx.execute_batch("RELEASE learning_candidates")?;
                outcome = "Candidates";
            }
            Err(StorageError::SecretDetected { .. } | StorageError::Serialization(_)) => {
                tx.execute_batch("ROLLBACK TO learning_candidates; RELEASE learning_candidates")?;
            }
            Err(error) => return Err(error),
        }
    }
    finish(
        tx,
        job,
        if matches!(
            reason,
            LearningEndReason::PipelineFailed | LearningEndReason::ProducerClosed
        ) {
            "Failed"
        } else {
            "Abandoned"
        },
        outcome,
        Some(reason),
        None,
        None,
        at_ns,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish(
    tx: &Connection,
    job: &LearningJob,
    state: &str,
    outcome: &str,
    reason: Option<LearningEndReason>,
    reviews: Option<&[LearningReviewDecision]>,
    operations: Option<&[OperationAudit]>,
    at_ns: i64,
) -> Result<(), StorageError> {
    tx.execute(
        "INSERT INTO learning_job_publications(task_id,attempt,outcome,reviews_json,operations_json,committed_at_ns)
         VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            job.task_id,
            job.attempt,
            outcome,
            reviews.map(serde_json::to_string).transpose().map_err(json_error)?,
            operations.map(serde_json::to_string).transpose().map_err(json_error)?,
            at_ns
        ],
    )?;
    tx.execute(
        "UPDATE learning_jobs SET state=?2, publication=?3, reason=?4, finished_at_ns=?5,
         generation=generation+1, revision=revision+1 WHERE task_id=?1",
        params![
            job.task_id,
            state,
            outcome,
            reason.map(LearningEndReason::as_str),
            at_ns
        ],
    )?;
    tx.execute(
        "DELETE FROM learning_job_evidence WHERE task_id=?1",
        [&job.task_id],
    )?;
    tx.execute(
        "DELETE FROM learning_job_staging WHERE task_id=?1",
        [&job.task_id],
    )?;
    Ok(())
}

pub(crate) fn json_error(error: serde_json::Error) -> StorageError {
    StorageError::Serialization(error.to_string())
}
fn command_hash(key: &LearningAttemptKey, change: &LearningAttemptChange) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("{key:?}:{change:?}").as_bytes())
    )
}
impl Database {
    /// The result belongs to this exact operation, not the job's latest authority.
    pub fn learning_attempt_receipt(
        &self,
        key: &LearningAttemptKey,
        change: &LearningAttemptChange,
    ) -> Result<Option<LearningAttemptKey>, StorageError> {
        let json: Option<String> = self.conn.query_row("SELECT result_key_json FROM learning_attempt_receipts WHERE task_id=?1 AND revision=?2 AND command_hash=?3", params![key.task_id,key.revision,command_hash(key,change)], |row| row.get(0)).optional()?;
        json.map(|json| serde_json::from_str(&json).map_err(json_error))
            .transpose()
    }
    pub fn learning_attempt_acknowledged(
        &self,
        key: &LearningAttemptKey,
        change: &LearningAttemptChange,
    ) -> Result<bool, StorageError> {
        Ok(self.learning_attempt_receipt(key, change)?.is_some())
    }
}

impl Database {
    /// The audit of the operations a job published: what each proposed, the review rationale
    /// and whether it applied or was stale. `None` when the job published no operations.
    pub fn learning_publication_operations(
        &self,
        task_id: &str,
    ) -> Result<Option<Vec<OperationAudit>>, StorageError> {
        let json: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT operations_json FROM learning_job_publications WHERE task_id=?1",
                [task_id],
                |row| row.get(0),
            )
            .optional()?;
        json.flatten()
            .map(|json| serde_json::from_str(&json).map_err(json_error))
            .transpose()
    }
}
