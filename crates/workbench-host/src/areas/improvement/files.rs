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
    FileScope as StoredScope, Refusal, Write, Written,
};
use workbench_protocol::{
    errors::{ErrorCode, WorkbenchError},
    ids::FileProposalId,
    namespaces::improvement::files::{
        DecideFileProposal, DiffHunk, DiffLine, DiffLineKind, FileDecision, FileKind,
        FileProposalDetail, FileProposalList, FileProposalSummary, FileScope, GetFileProposal,
        MAX_DIFF_LINES, MAX_HUNKS, MAX_LINE_BYTES, MAX_PROPOSALS, ProposalKind, ProposalState,
        ReviewSkip, ReviewStart, ReviewTargetList, ReviewTargetView, StartInstructionReview,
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
            ManualReviewOutcome::Admitted { .. } => ReviewStart::Started,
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
        let (hunks, truncated) = diff(&proposal);
        Ok(FileProposalDetail {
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
        if let Some(proposal) = self
            .open()?
            .file_proposal(&slug, &id)
            .map_err(storage_error)?
            && proposal.kind == FileProposalKind::FileEdit
            && proposal.state == FileProposalState::Pending
            && diff(&proposal).1
        {
            return Err(error(
                ErrorCode::LimitExceeded,
                "this change is too large to review in full; close it instead",
            ));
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
        let (result, message) = self.write(root, &proposal, &operation);
        let finished = self
            .storage
            .write_file_proposal(
                Write::FinishApply {
                    project: slug,
                    id,
                    operation_id: operation,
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
    ) -> (ApplyResult, Option<String>) {
        let found = self
            .runtime
            .review_targets(root)
            .into_iter()
            .find(|candidate| {
                candidate.target.scope == proposal.target.scope
                    && candidate.target.key == proposal.target.key
            });
        let Some(found) = found else {
            return (
                ApplyResult::Stale,
                Some("the file is no longer found where it was reviewed".into()),
            );
        };
        if found.target.path != proposal.target.path {
            return (
                ApplyResult::Stale,
                Some("another file now provides this one".into()),
            );
        }
        let Some(after_hash) = proposal.after_hash.as_deref() else {
            return (ApplyResult::NotWritten, Some("nothing to write".into()));
        };
        let token = sanitized(token);
        let Ok(relative) = found.path.strip_prefix(&found.anchor) else {
            return (
                ApplyResult::Stale,
                Some("the file is outside the place it may be written".into()),
            );
        };
        match apply::write_exact(
            &found.anchor,
            relative,
            &token,
            &proposal.base_hash,
            after_hash,
            &proposal.edits,
            apply::Hooks::default(),
        ) {
            Ok(apply::Written::Done) => (ApplyResult::Applied, None),
            Ok(apply::Written::Stale(why)) => (ApplyResult::Stale, Some(why.into())),
            Ok(apply::Written::Unsupported) => (
                ApplyResult::NotWritten,
                Some(
                    "this file system cannot replace a file safely, so nothing was written".into(),
                ),
            ),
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
        }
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
    if let Some(home) = std::env::var_os("HOME")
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

/// What each edit removes and adds, whole. The flag is true when a limit of the wire cut
/// something: such a proposal is never confirmed, because a person did not see all of it.
fn diff(proposal: &FileProposal) -> (Vec<DiffHunk>, bool) {
    let mut truncated = proposal.edits.len() > MAX_HUNKS;
    let mut total = 0;
    let mut hunks = Vec::new();
    for edit in proposal.edits.iter().take(MAX_HUNKS) {
        let mut lines = Vec::new();
        for (kind, text) in [
            (DiffLineKind::Removed, edit.original.as_str()),
            (DiffLineKind::Added, edit.text.as_str()),
        ] {
            if text.is_empty() {
                continue;
            }
            for line in text.lines() {
                if total >= MAX_DIFF_LINES {
                    truncated = true;
                    break;
                }
                let (line, cut_line) = cut(line, MAX_LINE_BYTES);
                truncated |= cut_line;
                total += 1;
                lines.push(DiffLine { kind, text: line });
            }
        }
        hunks.push(DiffHunk { lines });
    }
    (hunks, truncated)
}

#[cfg(test)]
mod tests;
