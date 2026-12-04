//! Subtracting from the lessons in use: typed retire, replace and merge candidates, the
//! snapshot of lessons they are read from, and the rules that keep a wrong subtraction
//! from reaching a reviewer.
//!
//! Only a boundary or manual job carries a lesson snapshot, so only those can propose a
//! subtraction; a Done or goal job can only add. Whether a change is *right* is the
//! independent reviewer's judgement (the criteria are in [`reviewer_instructions`]); the
//! rules here are the ones that can be decided without judgement.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use storage::learning_jobs::{LessonOperation, LessonOperationKind, LessonSourceRef};
use storage::memory::{Lesson, LessonScope};

use storage::file_proposals::FileProposalDraft;

use super::files::{self, FILE_REF_PREFIX, FileScopeSnapshot};
use super::{
    InspectLessonsArgs, LessonCandidate, LessonReview, MAX_CONTENT_BYTES, MAX_RATIONALE_BYTES,
    StackCandidateArgs, bound_output, bounded_text, purpose,
};
use crate::{AgentRuntime, RunConfig, RunId};

/// Prefix of the evidence reference of a lesson read with `inspect_lesson_snapshot`:
/// `lesson:n<index>@<revision>`. A subtraction must cite each lesson it consumes this way, so a
/// verdict is bound to the exact revision the reviewer read. The index, not the lesson id, is
/// cited: a production id is longer than the 128 bytes an evidence reference may have. That
/// short form lives only in tool input and output and means something only inside its job;
/// what is stored is `lesson:<id>@<revision>`, see [`stored_refs`].
const LESSON_REF_PREFIX: &str = "lesson:";
const MAX_SNAPSHOT_LESSONS: usize = 40;
const MAX_SNAPSHOT_BYTES: usize = 48 * 1024;
const MAX_MERGE_SOURCES: usize = 4;
const MAX_LESSON_PAGE: usize = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LessonChange {
    #[default]
    Add,
    Retire,
    Replace,
    Merge,
    /// Paragraph-level edits to one instruction file, applied only after a person confirms.
    FileEdit,
    /// An observation about one instruction file; nothing to apply.
    Advisory,
}

impl LessonChange {
    fn operation_kind(self) -> Option<LessonOperationKind> {
        match self {
            Self::Add => None,
            Self::Retire => Some(LessonOperationKind::Retire),
            Self::Replace => Some(LessonOperationKind::Replace),
            Self::Merge => Some(LessonOperationKind::Merge),
            Self::FileEdit => Some(LessonOperationKind::FileEdit),
            Self::Advisory => Some(LessonOperationKind::Advisory),
        }
    }

    fn is_file(self) -> bool {
        matches!(self, Self::FileEdit | Self::Advisory)
    }
}

/// The promoted lessons a job may subtract from, frozen when the job is admitted.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SubtractionScope {
    /// A manual review has no conversation: it may only compare these lessons with each other.
    pub manual: bool,
    pub lessons: Vec<SnapshotLesson>,
    pub omitted_lessons: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SnapshotLesson {
    pub id: String,
    pub revision: u64,
    pub scope: LessonScope,
    pub favorite: bool,
    pub content: String,
    /// The short handle of this lesson in the job's snapshot, `n<index>`.
    #[serde(default)]
    pub handle: String,
}

impl SnapshotLesson {
    fn reference(&self) -> String {
        let name = if self.handle.is_empty() {
            &self.id
        } else {
            &self.handle
        };
        format!("{LESSON_REF_PREFIX}{name}@{}", self.revision)
    }
}

/// The evidence references to store for a candidate: a snapshot lesson's job-local short
/// reference becomes `lesson:<id>@<revision>`, which names the lesson after the job is gone.
/// Every other reference passes through, and the candidate keeps the short form the reviewer
/// checks. A `lesson:` reference the snapshot does not hold is an error, so a job-local
/// handle can never be stored as if it were an id.
pub(crate) fn stored_refs(
    subtraction: Option<&SubtractionScope>,
    files: Option<&FileScopeSnapshot>,
    references: &[String],
) -> Result<Vec<String>, String> {
    references
        .iter()
        .map(|reference| {
            if reference.starts_with(FILE_REF_PREFIX) {
                return files
                    .and_then(|files| files.stored_ref(reference))
                    .ok_or_else(|| {
                        format!("{reference} is not a reference returned by inspect_file_snapshot")
                    });
            }
            if !reference.starts_with(LESSON_REF_PREFIX) {
                return Ok(reference.clone());
            }
            subtraction
                .and_then(|scope| {
                    scope
                        .lessons
                        .iter()
                        .find(|lesson| &lesson.reference() == reference)
                })
                .map(|lesson| format!("{LESSON_REF_PREFIX}{}@{}", lesson.id, lesson.revision))
                .ok_or_else(|| {
                    format!("{reference} is not a reference returned by inspect_lesson_snapshot")
                })
        })
        .collect()
}

/// A candidate after the rules here accepted it.
pub(super) struct ValidatedChange {
    pub content: String,
    pub scope: LessonScope,
    pub sources: Vec<LessonSourceRef>,
    pub file: Option<FileProposalDraft>,
}

pub(super) fn validate_candidate(
    subtraction: Option<&SubtractionScope>,
    files: Option<&FileScopeSnapshot>,
    staged: &[LessonCandidate],
    args: &StackCandidateArgs,
) -> Result<ValidatedChange, String> {
    let manual = subtraction.is_some_and(|scope| scope.manual) || files.is_some_and(|f| f.manual);
    let stored = stored_refs(subtraction, files, &args.evidence_refs)?;
    if manual
        && args.evidence_refs.iter().any(|reference| {
            !reference.starts_with(LESSON_REF_PREFIX) && !reference.starts_with(FILE_REF_PREFIX)
        })
    {
        return Err(
            "a manual review has no conversation to cite; cite lessons read with inspect_lesson_snapshot or files read with inspect_file_snapshot"
                .into(),
        );
    }
    if args.operation.is_file() {
        return validate_file_candidate(files, staged, args, stored);
    }
    if !args.target.as_deref().unwrap_or_default().is_empty() || !args.edits.is_empty() {
        return Err("target and edits belong to file_edit and advisory only".into());
    }
    if args.operation == LessonChange::Add {
        if manual {
            return Err(
                "a manual review cannot add a lesson: it has no conversation to learn from".into(),
            );
        }
        if !args.source_ids.is_empty() {
            return Err("an added lesson consumes no source lesson".into());
        }
        bounded_text(&args.content, MAX_CONTENT_BYTES, "content")?;
        let scope = args.scope.ok_or("scope is required to add a lesson")?;
        return Ok(ValidatedChange {
            content: args.content.clone(),
            scope,
            sources: Vec::new(),
            file: None,
        });
    }
    let scope = subtraction
        .ok_or("only a boundary or manual learning job can retire, replace or merge lessons")?;
    bounded_text(&args.reason, MAX_RATIONALE_BYTES, "reason")?;
    let wanted = match args.operation {
        LessonChange::Merge => 2..=MAX_MERGE_SOURCES,
        _ => 1..=1,
    };
    if !wanted.contains(&args.source_ids.len()) {
        return Err(format!(
            "this operation consumes {}..={} source lessons",
            wanted.start(),
            wanted.end()
        ));
    }
    let mut sources = Vec::new();
    let mut lesson_scope = None;
    for id in &args.source_ids {
        let lesson = scope
            .lessons
            .iter()
            .find(|lesson| &lesson.id == id)
            .ok_or_else(|| format!("{id} is not in this job's lesson snapshot"))?;
        if sources
            .iter()
            .any(|source: &LessonSourceRef| &source.id == id)
        {
            return Err("a source lesson may be named once".into());
        }
        if lesson.favorite {
            return Err(format!(
                "{id} is a favorite, the user's approval; it cannot be retired or changed"
            ));
        }
        if staged
            .iter()
            .any(|candidate| candidate.sources.iter().any(|source| &source.id == id))
        {
            return Err(format!(
                "{id} is already consumed by another candidate of this job"
            ));
        }
        if !args.evidence_refs.contains(&lesson.reference()) {
            return Err(format!(
                "evidence_refs must include {} for every source lesson",
                lesson.reference()
            ));
        }
        if *lesson_scope.get_or_insert(lesson.scope) != lesson.scope {
            return Err("source lessons must share one scope".into());
        }
        sources.push(LessonSourceRef {
            id: id.clone(),
            revision: lesson.revision,
        });
    }
    let lesson_scope = lesson_scope.ok_or("a source lesson is required")?;
    if args.scope.is_some_and(|given| given != lesson_scope) {
        return Err(
            "scope must match the source lessons; a change never moves a lesson between scopes"
                .into(),
        );
    }
    let content = if args.operation == LessonChange::Retire {
        if !args.content.trim().is_empty() {
            return Err("a retirement carries no body; put the explanation in reason".into());
        }
        String::new()
    } else {
        bounded_text(&args.content, MAX_CONTENT_BYTES, "content")?;
        if let Some((line, text)) = history_line(&args.content) {
            return Err(format!(
                "line {line} (\"{text}\") records what was removed instead of what holds now; write only the current guidance and put the explanation in reason"
            ));
        }
        args.content.clone()
    };
    Ok(ValidatedChange {
        content,
        scope: lesson_scope,
        sources,
        file: None,
    })
}

/// A candidate that edits or observes one instruction file. The agent names a file by handle
/// and paragraphs by index; the draft it becomes holds byte ranges of the bytes the snapshot
/// read, so nothing it says can point outside that file.
fn validate_file_candidate(
    files: Option<&FileScopeSnapshot>,
    staged: &[LessonCandidate],
    args: &StackCandidateArgs,
    stored: Vec<String>,
) -> Result<ValidatedChange, String> {
    let files =
        files.ok_or("only a boundary or manual learning job can change instruction files")?;
    bounded_text(&args.reason, MAX_RATIONALE_BYTES, "reason")?;
    if !args.content.is_empty() || !args.source_ids.is_empty() {
        return Err(
            "a file change carries no content or source lessons; use edits and reason".into(),
        );
    }
    let handle = args
        .target
        .as_deref()
        .ok_or("target is required: a file handle")?;
    let file = files
        .file(handle)
        .ok_or_else(|| format!("{handle} is not a file of this job's snapshot"))?;
    if !args.evidence_refs.contains(&file.reference()) {
        return Err(format!(
            "evidence_refs must include {} for the file it changes",
            file.reference()
        ));
    }
    if staged.iter().any(|candidate| {
        candidate
            .file
            .as_ref()
            .is_some_and(|draft| draft.target == file.target)
    }) {
        return Err(format!("{handle} already has a candidate in this job"));
    }
    let validated = if args.operation == LessonChange::Advisory {
        if !args.edits.is_empty() {
            return Err("an advisory carries no edits".into());
        }
        files::validate_advisory(file, stored)
    } else {
        files::validate_edit(file, &args.edits, stored)?
    };
    if args
        .scope
        .is_some_and(|given| given != lesson_scope_of(validated.scope))
    {
        return Err("scope must match the file; a change never moves a file between scopes".into());
    }
    Ok(ValidatedChange {
        content: String::new(),
        scope: lesson_scope_of(validated.scope),
        sources: Vec::new(),
        file: Some(validated.draft),
    })
}

fn lesson_scope_of(scope: storage::file_proposals::FileScope) -> LessonScope {
    match scope {
        storage::file_proposals::FileScope::Project => LessonScope::Project,
        storage::file_proposals::FileScope::User => LessonScope::User,
    }
}

/// The first line of a new lesson body that only records history ("削除済み: …",
/// "旧手順は廃止済み。"). The match is on the whole shape of a line, never on a word:
/// "ログイン不要で閲覧できる" is current guidance and passes.
pub(crate) fn history_line(content: &str) -> Option<(usize, &str)> {
    content
        .lines()
        .enumerate()
        .find(|(_, line)| is_history_line(line))
        .map(|(index, line)| (index + 1, line.trim()))
}

fn is_history_line(line: &str) -> bool {
    const LABELS: [&str; 9] = [
        "削除済み",
        "廃止済み",
        "撤去済み",
        "旧手順",
        "旧ルール",
        "旧仕様",
        "removed",
        "deleted",
        "deprecated",
    ];
    const ENDINGS: [&str; 10] = [
        "は削除済み",
        "は廃止済み",
        "は撤去済み",
        "を削除した",
        "を廃止した",
        "を削除しました",
        "を廃止しました",
        "was removed",
        "was deleted",
        "is deprecated",
    ];
    let text = line
        .trim()
        .trim_start_matches(['-', '*', '>', '#', '・', '•', ' ', '\t'])
        .trim();
    let lower = text.to_lowercase();
    let labelled = LABELS.iter().any(|label| {
        lower
            .strip_prefix(label)
            .is_some_and(|rest| rest.trim_start().starts_with([':', '：']))
    });
    let body = lower.trim_end_matches(['。', '.', '!', '！', ' ']);
    let ending = ENDINGS.iter().any(|ending| body.ends_with(ending));
    labelled || ending
}

/// A user-scope change reaches every project, so approving one needs a stated reason it
/// holds in all of them. A change confined to one project is a reject.
pub(super) fn require_cross_project_basis(
    candidate: &LessonCandidate,
    review: &LessonReview,
) -> Result<(), String> {
    if candidate.change == LessonChange::Add || candidate.scope != LessonScope::User {
        return Ok(());
    }
    match review.cross_project_basis.as_deref() {
        Some(basis) => bounded_text(basis, MAX_RATIONALE_BYTES, "cross_project_basis"),
        None => Err(
            "approving a user-scope change requires cross_project_basis: why it holds in every project. If it holds in one project only, reject it"
                .into(),
        ),
    }
}

/// The candidates that add lessons, then the ones that change existing lessons, each in
/// staging order. Review decisions are stored in this order.
pub(crate) fn ordered(
    candidates: &[LessonCandidate],
) -> (Vec<&LessonCandidate>, Vec<&LessonCandidate>) {
    candidates
        .iter()
        .partition(|candidate| candidate.change == LessonChange::Add)
}

/// The operation a subtraction candidate publishes as; `slot` is its 1-based position among
/// the operations and names the replacement lesson. `evidence` is what is stored, from
/// [`stored_refs`].
pub(crate) fn operation(
    project: &str,
    task_id: &str,
    candidate: &LessonCandidate,
    slot: usize,
    evidence: &[String],
) -> Option<LessonOperation> {
    let kind = candidate.change.operation_kind()?;
    let replacement = (!matches!(
        kind,
        LessonOperationKind::Retire | LessonOperationKind::FileEdit | LessonOperationKind::Advisory
    ))
    .then(|| Lesson {
        id: format!("{project}:{task_id}:op{slot}"),
        project: project.into(),
        task_id: task_id.into(),
        content: candidate.content.clone(),
        evidence: serde_json::to_string(evidence).expect("evidence references serialize"),
        scope: candidate.scope,
    });
    Some(LessonOperation {
        kind,
        sources: candidate.sources.clone(),
        replacement,
        reason: candidate.reason.clone(),
        file: candidate.file.clone(),
    })
}

impl AgentRuntime {
    /// The promoted lessons a job in `project` may subtract from, as they are now. `None`
    /// when there are none or they cannot be read: the job then only adds lessons.
    pub(crate) fn capture_subtraction_scope(
        &self,
        project: &str,
        manual: bool,
    ) -> Option<SubtractionScope> {
        let read = self.with_storage_reader(|db| {
            db.boundary_memory(project)?
                .into_iter()
                .map(|entry| {
                    Ok(SnapshotLesson {
                        revision: db.memory_revision(&entry.lesson.id)?,
                        id: entry.lesson.id,
                        scope: entry.lesson.scope,
                        favorite: entry.favorite,
                        content: entry.lesson.content,
                        handle: String::new(),
                    })
                })
                .collect::<Result<Vec<_>, storage::StorageError>>()
        });
        let lessons = match read {
            Ok(Some(lessons)) => lessons,
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(%error, "lesson snapshot unavailable; the job only adds lessons");
                return None;
            }
        };
        let total = lessons.len();
        let mut bytes = 0;
        let kept: Vec<_> = lessons
            .into_iter()
            .take(MAX_SNAPSHOT_LESSONS)
            .take_while(|lesson| {
                bytes += lesson.content.len();
                bytes <= MAX_SNAPSHOT_BYTES
            })
            .enumerate()
            .map(|(index, lesson)| SnapshotLesson {
                handle: format!("n{index}"),
                ..lesson
            })
            .collect();
        (!kept.is_empty()).then(|| SubtractionScope {
            manual,
            omitted_lessons: total - kept.len(),
            lessons: kept,
        })
    }

    pub(crate) fn inspect_lesson_snapshot(
        &self,
        caller: RunId,
        config: &RunConfig,
        args: InspectLessonsArgs,
    ) -> Result<Value, String> {
        let (_, extraction, review) = purpose(caller, config)?;
        let snapshot = self.learning_snapshot(caller, config)?;
        let scope = snapshot
            .subtraction
            .as_ref()
            .ok_or("this learning job has no lesson snapshot")?;
        if !(1..=MAX_LESSON_PAGE).contains(&args.limit) {
            return Err("limit must be between 1 and 4".into());
        }
        if args.offset > scope.lessons.len() {
            return Err("offset exceeds lesson count".into());
        }
        let page: Vec<_> = scope
            .lessons
            .iter()
            .skip(args.offset)
            .take(args.limit)
            .collect();
        let references: Vec<_> = page.iter().map(|lesson| lesson.reference()).collect();
        let next = args.offset + page.len();
        let output = json!({
            "lessons": page.iter().map(|lesson| json!({
                "reference": lesson.reference(), "id": lesson.id, "revision": lesson.revision,
                "scope": lesson.scope, "favorite": lesson.favorite, "content": lesson.content,
            })).collect::<Vec<_>>(),
            "manual": scope.manual, "omitted_lessons": scope.omitted_lessons,
            "next_offset": (next < scope.lessons.len()).then_some(next),
            "total": scope.lessons.len(),
        });
        bound_output(&output)?;
        let mut staging = self
            .shared
            .lesson_staging
            .lock()
            .map_err(|error| error.to_string())?;
        let inspected = if review {
            &mut staging.reviews.entry(caller).or_default().inspected
        } else {
            let entry = staging
                .extractions
                .get_mut(&extraction)
                .ok_or("extraction stage is unavailable")?;
            entry.source_inspected = true;
            &mut entry.inspected
        };
        inspected.extend(references);
        Ok(output)
    }
}

/// What the extractor of a subtraction-capable job is told, after the common instruction.
pub(crate) fn extractor_instructions(scope: &SubtractionScope) -> String {
    let source = if scope.manual {
        "This is a manual review: there is no conversation. Compare the listed lessons with each other, and cite only lessons."
    } else {
        "Besides adding lessons, you may change the lessons already in use when this conversation's evidence shows one is wrong, duplicated or contradicted."
    };
    format!(
        "{source} Read them with inspect_lesson_snapshot; each has an exact reference (lesson:n<index>@<revision>) that must appear in evidence_refs of every candidate that consumes it. Submit stack_lesson_candidate with operation retire (one source, no content), replace (one source and the full new body) or merge (2-4 sources and one body that keeps every condition of each). Put why in reason, never in content: the body states only what a reader should do now. Do not write lines that record what was removed or replaced, and do not retire a lesson only because it is old or unused. A favorite lesson cannot be changed. Never move a lesson between scopes. When the evidence does not clearly support a change, submit nothing."
    )
}

/// The criteria of the independent reviewer of a subtraction-capable job.
pub(crate) fn reviewer_instructions(scope: &SubtractionScope) -> String {
    let _ = scope;
    "Some candidates retire, replace or merge lessons already in use. For each, read every source lesson with inspect_lesson_snapshot and cite its reference. Approve only if you can show that nothing the sources require is lost: every condition, exception, approver and safety rule they state survives in the new body, or the source is provably obsolete or contradicted by evidence you read. Reject a change that drops a condition, merges lessons that differ in an approver or a safety rule, or retires a lesson only for being old. Reject any body that contains a line recording what was removed or replaced (for example a line starting with 'removed:' or saying a step 'was deleted'); that belongs in the reason. A user-scope change reaches every project: approve it only when you can state in cross_project_basis why it holds in all of them, and reject it when it holds in one project only. A scope change is always a reject.".into()
}
