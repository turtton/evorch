//! Instruction-file review in the host: who may start one, what a person sees of a proposal,
//! and the only place a skill or `AGENTS.md` is ever written.
//!
//! A person's confirmation names a proposal and the digest they saw. Nothing else reaches the
//! file: the host reads the proposal from its own store, resolves the target again from the
//! project's canonical root, and [`apply::write_exact`] writes the previewed bytes only if the
//! file still is the one the proposal was made from. The receipt (`Applying`) is stored before
//! the first byte is written, so a stop in between is accounted for by [`InstructionReview::recover`]
//! from the file's digest and never by writing again.
mod apply;

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use runtime::AgentRuntime;
use runtime::learning::FileSelection;
use runtime::learning_manual::{ManualReviewOutcome, ManualReviewRequest, ManualSkip};
use storage::file_proposals::{
    ApplyResult, FileKind as StoredKind, FileProposal, FileProposalKind, FileProposalState,
    FileScope as StoredScope, Refusal, Write, Written, content_hash,
};
use workbench_protocol::{
    errors::{ErrorCode, WorkbenchError},
    ids::FileProposalId,
    namespaces::improvement::files::{
        DecideFileProposal, DiffHunk, DiffLine, DiffLineKind, FileDecision, FileKind,
        FileProposalDetail, FileProposalList, FileProposalSummary, FileScope, GetFileProposal,
        GetReviewJob, MAX_DIFF_LINES, MAX_HUNKS, MAX_LINE_BYTES, MAX_PROPOSALS, ProposalKind,
        ProposalState, ReviewJobState, ReviewJobStatus, ReviewSkip, ReviewStart, ReviewTargetList,
        ReviewTargetView, StartInstructionReview,
    },
};

use crate::areas::diagnostics::read_ops::SlugOf;
use crate::queries::{error, storage_error};

#[derive(Clone)]
pub(crate) struct InstructionReview {
    runtime: AgentRuntime,
    storage: storage::StorageHandle,
    database: PathBuf,
    slug: SlugOf,
    enabled: bool,
    /// Runs right after the first look at the file, before anything else is decided.
    #[cfg(test)]
    after_first_look: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

impl InstructionReview {
    pub(crate) fn new(
        runtime: AgentRuntime,
        storage: storage::StorageHandle,
        database: PathBuf,
        slug: SlugOf,
        enabled: bool,
    ) -> Self {
        Self {
            runtime,
            storage,
            database,
            slug,
            enabled,
            #[cfg(test)]
            after_first_look: None,
        }
    }

    fn open(&self) -> Result<storage::Database, WorkbenchError> {
        storage::Database::open_read_only(&self.database).map_err(storage_error)
    }

    /// Asks for a review of what the request chose. A user-scope file is reviewed only when
    /// the request lists its key, and only keys of files the core itself lists are accepted.
    pub(crate) fn start(
        &self,
        root: &Path,
        start: &StartInstructionReview,
    ) -> Result<ReviewStart, WorkbenchError> {
        let offered = self.runtime.review_targets(root);
        let mut user_files = Vec::new();
        for chosen in &start.user_files {
            let known = offered.iter().any(|candidate| {
                candidate.target.scope == StoredScope::User && candidate.target.key == chosen.key
            });
            if !known {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "that file is not one of the reviewable user files",
                ));
            }
            user_files.push((StoredScope::User, chosen.key.clone()));
        }
        let outcome = self.runtime.request_manual_review(
            start.operation_id.as_str(),
            ManualReviewRequest {
                project_root: Some(root.to_path_buf()),
                memory: start.memory,
                files: FileSelection {
                    project_instructions: start.project_instructions,
                    project_skills: start.project_skills,
                    user_files,
                },
            },
        );
        Ok(match outcome {
            ManualReviewOutcome::Admitted { task_id } => ReviewStart::Started { job: task_id },
            ManualReviewOutcome::Skipped(skip) => ReviewStart::Skipped {
                reason: match skip {
                    ManualSkip::Disabled => ReviewSkip::Disabled,
                    ManualSkip::NoRoute => ReviewSkip::NoRoute,
                    ManualSkip::NoLessons | ManualSkip::NothingToReview => {
                        ReviewSkip::NothingToReview
                    }
                    ManualSkip::Duplicate => ReviewSkip::Duplicate,
                    ManualSkip::Quota => ReviewSkip::Quota,
                    ManualSkip::Failed(_) => ReviewSkip::Failed,
                },
            },
        })
    }

    /// Where a review this person started stands, read from the learning job itself.
    pub(crate) fn job_status(
        &self,
        root: &Path,
        get: &GetReviewJob,
    ) -> Result<ReviewJobStatus, WorkbenchError> {
        use storage::learning_jobs::LearningJobState as Job;
        let slug = (self.slug)(root);
        let job = self
            .runtime
            .learning_job_queue()
            .ok_or_else(|| error(ErrorCode::NotFound, "unknown review"))?
            .job(&get.job)
            .map_err(storage_error)?
            .filter(|job| job.project == slug)
            .ok_or_else(|| error(ErrorCode::NotFound, "unknown review"))?;
        let proposals = self
            .open()?
            .file_proposals_of_task(&slug, &get.job)
            .map_err(storage_error)?;
        Ok(ReviewJobStatus {
            state: match job.state {
                Job::Pending | Job::Started | Job::Interrupted => ReviewJobState::Running,
                Job::Finished => ReviewJobState::Finished,
                Job::Failed => ReviewJobState::Failed,
                Job::Abandoned => ReviewJobState::Stopped,
            },
            proposals: u32::try_from(proposals).unwrap_or(u32::MAX),
        })
    }

    pub(crate) fn targets(&self, root: &Path) -> ReviewTargetList {
        let targets = self
            .runtime
            .review_targets(root)
            .into_iter()
            .map(|candidate| ReviewTargetView {
                scope: scope_of(candidate.target.scope),
                kind: kind_of(candidate.target.kind),
                key: candidate.target.key.clone(),
                label: candidate.target.label.clone(),
                location: location(root, &candidate.target),
            })
            .collect();
        ReviewTargetList {
            enabled: self.enabled,
            targets,
        }
    }

    /// The proposals a person can still act on or has just seen settle; a closed one is not
    /// listed.
    pub(crate) fn list(&self, root: &Path) -> Result<FileProposalList, WorkbenchError> {
        let slug = (self.slug)(root);
        let proposals = self
            .open()?
            .file_proposals(&slug, MAX_PROPOSALS)
            .map_err(storage_error)?;
        Ok(FileProposalList {
            proposals: proposals
                .iter()
                .filter(|proposal| proposal.state != FileProposalState::Dismissed)
                .map(summary)
                .collect(),
        })
    }

    pub(crate) fn get(
        &self,
        root: &Path,
        get: &GetFileProposal,
    ) -> Result<FileProposalDetail, WorkbenchError> {
        let slug = (self.slug)(root);
        let proposal = self
            .open()?
            .file_proposal(&slug, get.proposal.as_str())
            .map_err(storage_error)?
            .ok_or_else(|| error(ErrorCode::NotFound, "unknown proposal"))?;
        let current = self.current_text(root, &proposal);
        let (hunks, truncated) = diff(&proposal, current.as_deref());
        let preview_digest = preview_digest(&proposal, &hunks, truncated);
        Ok(FileProposalDetail {
            preview_digest,
            summary: summary(&proposal),
            reason: cut(&proposal.reason, 1024).0,
            review_rationale: cut(&proposal.review_rationale, 1024).0,
            location: location(root, &proposal.target),
            hunks,
            truncated,
            message: stale_message(&proposal),
        })
    }

    pub(crate) fn dismiss(
        &self,
        root: &Path,
        decide: &DecideFileProposal,
    ) -> Result<FileDecision, WorkbenchError> {
        let slug = (self.slug)(root);
        let written = self
            .storage
            .write_file_proposal(
                Write::Dismiss {
                    project: slug,
                    id: decide.proposal.as_str().to_owned(),
                    expected_digest: decide.expected_digest.clone(),
                },
                SystemTime::now(),
            )
            .map_err(storage_error)?;
        decision(written, None)
    }

    /// Writes the confirmed edit. Every refusal leaves the file untouched.
    pub(crate) fn confirm(
        &self,
        root: &Path,
        decide: &DecideFileProposal,
    ) -> Result<FileDecision, WorkbenchError> {
        let slug = (self.slug)(root);
        let id = decide.proposal.as_str().to_owned();
        let operation = decide.operation_id.as_str().to_owned();
        let mut changed_since_review = false;
        if let Some(proposal) = self
            .open()?
            .file_proposal(&slug, &id)
            .map_err(storage_error)?
            && proposal.kind == FileProposalKind::FileEdit
            && proposal.state == FileProposalState::Pending
        {
            let current = self.current_text(root, &proposal);
            #[cfg(test)]
            if let Some(hook) = &self.after_first_look {
                hook();
            }
            changed_since_review = current.is_none();
            let (hunks, truncated) = diff(&proposal, current.as_deref());
            if truncated {
                return Err(error(
                    ErrorCode::LimitExceeded,
                    "this change is too large to review in full; close it instead",
                ));
            }
            // While the file is still the one the proposal was made from, what is confirmed is what
            // it shows now with its place: a change shown otherwise, or whose place cannot be shown,
            // is read again first. A file that is no longer that one is not read again and is not
            // written: the proposal is recorded as stale below, whatever the file holds by then.
            let shown = preview_digest(&proposal, &hunks, truncated);
            if current.is_some() && (shown.is_none() || shown != decide.preview_digest) {
                return Err(error(
                    ErrorCode::StaleRevision,
                    "the change could not be shown in its place in the file as you saw it; read it again and decide again",
                ));
            }
        }
        let begun = self
            .storage
            .write_file_proposal(
                Write::BeginApply {
                    project: slug.clone(),
                    id: id.clone(),
                    expected_digest: decide.expected_digest.clone(),
                    operation_id: operation.clone(),
                },
                SystemTime::now(),
            )
            .map_err(storage_error)?;
        let proposal = match begun {
            Written::Changed(proposal) => *proposal,
            other => return decision(other, None),
        };
        if changed_since_review {
            // The file or the place of it was not the one reviewed when it was first looked at.
            // It is not looked at again for a write: bytes restored in the meantime were never
            // shown in their place, so the person has to see the change again.
            return self.finish(
                slug,
                id,
                operation,
                ApplyResult::Stale,
                Some("the file is no longer the one this change was made from".into()),
            );
        }
        let (result, message) = match self.write(root, &proposal, &operation) {
            Ok(done) => done,
            // The write may have left a change in a directory that moved away. The receipt stays
            // open and the person is told: it is neither applied nor refused.
            Err(unresolved) => {
                tracing::error!(proposal = %id, %unresolved, "a confirmed file edit is unresolved");
                return Err(error(ErrorCode::Internal, &unresolved));
            }
        };
        self.finish(slug, id, operation, result, message)
    }

    fn finish(
        &self,
        project: String,
        id: String,
        operation_id: String,
        result: ApplyResult,
        message: Option<String>,
    ) -> Result<FileDecision, WorkbenchError> {
        let finished = self
            .storage
            .write_file_proposal(
                Write::FinishApply {
                    project,
                    id,
                    operation_id,
                    result,
                },
                SystemTime::now(),
            )
            .map_err(storage_error)?;
        decision(finished, message)
    }

    /// The write itself. An answer of `NotWritten` means the file is as it was.
    fn write(
        &self,
        root: &Path,
        proposal: &FileProposal,
        token: &str,
    ) -> Result<(ApplyResult, Option<String>), String> {
        let found = self
            .runtime
            .review_targets(root)
            .into_iter()
            .find(|candidate| {
                candidate.target.scope == proposal.target.scope
                    && candidate.target.key == proposal.target.key
            });
        let Some(found) = found else {
            return Ok((
                ApplyResult::Stale,
                Some("the file is no longer found where it was reviewed".into()),
            ));
        };
        if found.target.path != proposal.target.path {
            return Ok((
                ApplyResult::Stale,
                Some("another file now provides this one".into()),
            ));
        }
        let Some(after_hash) = proposal.after_hash.as_deref() else {
            return Ok((ApplyResult::NotWritten, Some("nothing to write".into())));
        };
        let token = sanitized(token);
        let Ok(relative) = found.path.strip_prefix(&found.anchor) else {
            return Ok((
                ApplyResult::Stale,
                Some("the file is outside the place it may be written".into()),
            ));
        };
        let written = apply::write_exact(
            &found.anchor,
            relative,
            &token,
            &proposal.base_hash,
            after_hash,
            &proposal.edits,
            apply::Hooks::default(),
        );
        Ok(match written {
            Ok(apply::Written::Done) => (ApplyResult::Applied, None),
            #[cfg(unix)]
            Ok(apply::Written::Unresolved(why)) => {
                return Err(format!(
                    "the file's directory moved while the change was being written and it could not be put back: {why}; the file was not confirmed as written or as untouched"
                ));
            }
            Ok(apply::Written::Stale(why)) => (ApplyResult::Stale, Some(why.into())),
            Ok(apply::Written::Unsupported) => (
                ApplyResult::NotWritten,
                Some(
                    "this file system cannot replace a file safely, so nothing was written".into(),
                ),
            ),
            #[cfg(unix)]
            Ok(apply::Written::Kept(name)) => (
                ApplyResult::Stale,
                Some(format!(
                    "another edit was saved while this one was applied; it is kept in the file {name} beside the original"
                )),
            ),
            Err(error) => {
                tracing::warn!(%error, "writing a confirmed file edit failed");
                (
                    self.settle(&found.anchor, relative, proposal),
                    Some("the file could not be written".into()),
                )
            }
        })
    }

    /// The text of the file a proposal is about, only while it is still the one the proposal
    /// was made from: the lines around a change are shown from it.
    fn current_text(&self, root: &Path, proposal: &FileProposal) -> Option<String> {
        let found = self
            .runtime
            .review_targets(root)
            .into_iter()
            .find(|candidate| {
                candidate.target.scope == proposal.target.scope
                    && candidate.target.key == proposal.target.key
                    && candidate.target.path == proposal.target.path
            })?;
        let relative = found.path.strip_prefix(&found.anchor).ok()?;
        let text = apply::read_text(&found.anchor, relative).ok().flatten()?;
        (content_hash(text.as_bytes()) == proposal.base_hash).then_some(text)
    }

    /// What the file's bytes say about an apply whose end was not recorded: the result if they
    /// are the result, "not written" if they are the original, stale otherwise.
    fn settle(&self, anchor: &Path, relative: &Path, proposal: &FileProposal) -> ApplyResult {
        let current = apply::digest_of(anchor, relative).ok().flatten();
        match current {
            Some(digest) if Some(&digest) == proposal.after_hash.as_ref() => ApplyResult::Applied,
            Some(digest) if digest == proposal.base_hash => ApplyResult::NotWritten,
            _ => ApplyResult::Stale,
        }
    }

    /// Accounts for every apply a stop interrupted. It never writes.
    pub(crate) fn recover(&self) {
        let Ok(database) = self.open() else {
            return;
        };
        let Ok(interrupted) = database.applying_file_proposals() else {
            return;
        };
        for proposal in interrupted {
            let Some(operation) = proposal.apply_operation_id.clone() else {
                continue;
            };
            // A read only: the file's own directory is the best anchor left after a stop.
            let path = Path::new(&proposal.target.path);
            let result = match (path.parent(), path.file_name()) {
                (Some(anchor), Some(name)) => self.settle(anchor, Path::new(name), &proposal),
                _ => ApplyResult::Stale,
            };
            if let Err(error) = self.storage.write_file_proposal(
                Write::FinishApply {
                    project: proposal.project.clone(),
                    id: proposal.id.clone(),
                    operation_id: operation,
                    result,
                },
                SystemTime::now(),
            ) {
                tracing::warn!(%error, "an interrupted file apply could not be accounted for");
            }
        }
    }
}

fn sanitized(token: &str) -> String {
    token
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(24)
        .collect()
}

fn decision(written: Written, message: Option<String>) -> Result<FileDecision, WorkbenchError> {
    let (proposal, changed) = match written {
        Written::Changed(proposal) => (*proposal, true),
        Written::AlreadyDone(proposal) => (*proposal, false),
        Written::Refused(refusal) => return Err(refusal_error(&refusal)),
    };
    let id = FileProposalId::new(proposal.id.clone())
        .map_err(|_| error(ErrorCode::Internal, "stored proposal id is malformed"))?;
    let state = state_of(proposal.state);
    let message = message.or_else(|| stale_message(&proposal));
    Ok(FileDecision {
        proposal: id,
        state,
        changed,
        message,
    })
}

fn refusal_error(refusal: &Refusal) -> WorkbenchError {
    match refusal {
        Refusal::NotFound => error(ErrorCode::NotFound, "unknown proposal"),
        Refusal::DigestMismatch => error(
            ErrorCode::StaleRevision,
            "the proposal changed since it was read; read it again and decide again",
        ),
        Refusal::WrongState(_) => error(
            ErrorCode::Conflict,
            "the proposal is not waiting for a decision",
        ),
        Refusal::NotAnEdit => error(
            ErrorCode::InvalidRequest,
            "an observation has nothing to apply; it can only be closed",
        ),
        Refusal::TargetBusy => error(
            ErrorCode::Conflict,
            "another change to this file is being applied",
        ),
    }
}

fn stale_message(proposal: &FileProposal) -> Option<String> {
    (proposal.state == FileProposalState::Stale).then(|| {
        "The file is no longer what this proposal was made from; ask for a new review.".to_owned()
    })
}

fn scope_of(scope: StoredScope) -> FileScope {
    match scope {
        StoredScope::Project => FileScope::Project,
        StoredScope::User => FileScope::User,
    }
}

fn kind_of(kind: StoredKind) -> FileKind {
    match kind {
        StoredKind::AgentsMd => FileKind::AgentsMd,
        StoredKind::Skill => FileKind::Skill,
    }
}

fn state_of(state: FileProposalState) -> ProposalState {
    match state {
        FileProposalState::Pending => ProposalState::Pending,
        FileProposalState::Applying => ProposalState::Applying,
        FileProposalState::Applied => ProposalState::Applied,
        FileProposalState::Dismissed => ProposalState::Dismissed,
        FileProposalState::Stale => ProposalState::Stale,
    }
}

/// Where a person finds the file: relative to the project for its own files, to the home
/// directory for a user file. No other absolute path leaves the core.
fn location(root: &Path, target: &storage::file_proposals::FileTarget) -> String {
    let path = Path::new(&target.path);
    if let Ok(canonical) = root.canonicalize()
        && let Ok(relative) = path.strip_prefix(&canonical)
    {
        return relative.display().to_string();
    }
    if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        && let Ok(relative) = path.strip_prefix(Path::new(&home))
    {
        return format!("~/{}", relative.display());
    }
    target.label.clone()
}

fn summary(proposal: &FileProposal) -> FileProposalSummary {
    let id = FileProposalId::new(proposal.id.clone())
        .unwrap_or_else(|_| FileProposalId::new("fp-invalid").expect("a valid id"));
    FileProposalSummary {
        proposal: id,
        kind: match proposal.kind {
            FileProposalKind::FileEdit => ProposalKind::FileEdit,
            FileProposalKind::Advisory => ProposalKind::Advisory,
        },
        state: state_of(proposal.state),
        scope: scope_of(proposal.target.scope),
        file_kind: kind_of(proposal.target.kind),
        target: cut(&proposal.target.label, 256).0,
        headline: cut(proposal.reason.lines().next().unwrap_or(""), 512).0,
        digest: proposal.digest.clone(),
        created_ms: u64::try_from(proposal.created_at_ns / 1_000_000).unwrap_or(0),
    }
}

/// `text` cut to at most `max` bytes at a character boundary, and whether it was cut.
fn cut(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_owned(), false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

/// The lines kept on each side of a change, so a person sees where it stands.
const CONTEXT_LINES: usize = 2;
/// What the context of every hunk may add to the lines of the changes.
const CONTEXT_RESERVE: usize = MAX_HUNKS * CONTEXT_LINES * 2;

/// What each edit removes and adds, whole, with the lines around it and the heading above it
/// when `file` is the file the proposal was made from. The flag is true when a limit of the
/// wire cut something: such a proposal is never confirmed, because a person did not see all
/// of it.
fn diff(proposal: &FileProposal, file: Option<&str>) -> (Vec<DiffHunk>, bool) {
    let mut truncated = proposal.edits.len() > MAX_HUNKS;
    let mut total = 0;
    let mut hunks = Vec::new();
    for edit in proposal.edits.iter().take(MAX_HUNKS) {
        let place = file.and_then(|file| place_of(file, edit.start, edit.end));
        let mut lines = Vec::new();
        if let Some(place) = &place {
            for line in &place.before {
                lines.push(DiffLine {
                    kind: DiffLineKind::Context,
                    text: cut(line, MAX_LINE_BYTES).0,
                });
            }
        }
        for (kind, text) in [
            (DiffLineKind::Removed, edit.original.as_str()),
            (DiffLineKind::Added, edit.text.as_str()),
        ] {
            if text.is_empty() {
                continue;
            }
            for line in text.lines() {
                if total >= MAX_DIFF_LINES - CONTEXT_RESERVE {
                    truncated = true;
                    break;
                }
                let (line, cut_line) = cut(line, MAX_LINE_BYTES);
                truncated |= cut_line;
                total += 1;
                lines.push(DiffLine { kind, text: line });
            }
        }
        if let Some(place) = &place {
            for line in &place.after {
                lines.push(DiffLine {
                    kind: DiffLineKind::Context,
                    text: cut(line, MAX_LINE_BYTES).0,
                });
            }
        }
        hunks.push(DiffHunk {
            start_line: place.as_ref().map(|place| place.line),
            heading: place
                .and_then(|place| place.heading)
                .map(|heading| cut(&heading, MAX_LINE_BYTES).0),
            lines,
        });
    }
    (hunks, truncated)
}

/// Names a diff as a person sees it: the proposal's digest and every hunk with its place. `None`
/// unless each edit has its place in the file and nothing was cut, so that what cannot be shown
/// whole is never confirmed.
fn preview_digest(proposal: &FileProposal, hunks: &[DiffHunk], truncated: bool) -> Option<String> {
    if proposal.kind != FileProposalKind::FileEdit
        || truncated
        || hunks.is_empty()
        || hunks.iter().any(|hunk| hunk.start_line.is_none())
    {
        return None;
    }
    let bytes = serde_json::to_vec(&(&proposal.digest, hunks)).ok()?;
    Some(content_hash(&bytes))
}

/// Where the bytes `start..end` of a file stand.
struct Place {
    /// 1-based line of `start`.
    line: u32,
    heading: Option<String>,
    before: Vec<String>,
    after: Vec<String>,
}

fn place_of(file: &str, start: usize, end: usize) -> Option<Place> {
    let (head, tail) = (file.get(..start)?, file.get(end..)?);
    let line = u32::try_from(head.matches('\n').count() + 1).ok()?;
    // The heading is the last `#` line above the change outside a code fence.
    let (mut heading, mut fenced) = (None, false);
    for text in head.lines() {
        if text.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if !fenced && text.starts_with('#') {
            heading = Some(text.trim_end().to_owned());
        }
    }
    // Only whole lines count: a change inside a line shows that line's start as context.
    let upper: Vec<&str> = head.lines().collect();
    let upper = if head.ends_with('\n') || head.is_empty() {
        &upper[..]
    } else {
        &upper[..upper.len().saturating_sub(1)]
    };
    let upper: Vec<&&str> = upper
        .iter()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let before = upper[upper.len().saturating_sub(CONTEXT_LINES)..]
        .iter()
        .map(|line| (**line).to_owned())
        .collect();
    let lower = if end > 0 && !file[..end].ends_with('\n') {
        tail.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        tail
    };
    let after = lower
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(CONTEXT_LINES)
        .map(str::to_owned)
        .collect();
    Some(Place {
        line,
        heading,
        before,
        after,
    })
}

#[cfg(test)]
mod tests;
