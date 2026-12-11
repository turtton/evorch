//! The reads of a member's trials: the cards, one trial's summary and one page of its
//! conversation, and the structured completion notice of a group.
//!
//! Everything a reply carries is read through the shared
//! [`EvaluationInspector`](eval::inspection::EvaluationInspector), which never changes a file (a
//! trial that still runs is read through its database's side files without creating or writing
//! any). Text that reaches a client has its secrets masked over the whole text first and is cut
//! afterwards, so a cut can never leave the start of a secret behind.
use super::{EvaluationArea, EvaluationRead, member_summary, problem_kind};
use crate::areas::diagnostics::read_ops::{digest_of, first_line};
use crate::queries::{error, masked};
use eval::inspection::{
    Artifact, ArtifactProblem, ChangedFile, DiffSummary, EvaluationInspector,
    EvaluationMemberSnapshot, EvaluationTrialSnapshot, FileState, NoticeOutcome, TrialKey,
    TrialState, parse_notice,
};
use std::path::Path;
use workbench_protocol::{
    errors::{ErrorCode, WorkbenchError},
    ids::ThreadId,
    management::ArtifactPresence,
    namespaces::{
        diagnostics::ReadOutcome,
        evaluation::{
            EvaluationAnswerRef, EvaluationChangedFile, EvaluationCheckTally,
            EvaluationDeniedRequest, EvaluationGroupNotice, EvaluationMemberTrials,
            EvaluationNoticeThread, EvaluationProblemKind, EvaluationRunLine, EvaluationRunStatus,
            EvaluationTranscriptCursor, EvaluationTranscriptEntry, EvaluationTranscriptKind,
            EvaluationTranscriptPage, EvaluationTrialArtifact, EvaluationTrialCard,
            EvaluationTrialProblem, EvaluationTrialRef, EvaluationTrialReported,
            EvaluationTrialResult, EvaluationTrialState, EvaluationTrialSummary,
            EvaluationVerification, GetEvaluationTranscript, GetEvaluationTrial,
            ListEvaluationTrials, MAX_ANSWER_HEADING_BYTES, MAX_CARD_REASON_BYTES,
            MAX_CHANGED_FILES, MAX_CHANGED_PATH_BYTES, MAX_NOTICE_TEXT_BYTES,
            MAX_TRANSCRIPT_TOOL_BYTES, MAX_TRIAL_LIST, MAX_TRIAL_PROBLEMS, MAX_TRIAL_TIME_BYTES,
            validate_target_name,
        },
    },
};

/// Longest `input` or `reason` of a denied request a summary lists.
const DENIED_TEXT_BYTES: usize = 512;
/// Longest verify command a summary shows.
const VERIFY_COMMAND_BYTES: usize = 4096;
/// Longest tail of the verify command's output a summary shows.
const VERIFY_TAIL_BYTES: usize = 8192;
/// The version tag of a transcript cursor.
const CURSOR_TAG: &str = "v1";

/// `text` with every secret masked, the control characters a view text does not allow dropped, and
/// the result cut to `max` bytes on a character boundary. The same text always gives the same
/// result, which the transcript's byte offsets rely on.
pub(super) fn public_text(text: &str, max: usize) -> String {
    let mut clean = public_whole(text);
    let mut end = clean.len().min(max);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    clean.truncate(end);
    clean
}

/// [`public_text`] without the cut.
fn public_whole(text: &str) -> String {
    masked(text)
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
        .collect()
}

fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

impl EvaluationArea {
    /// Start or join the read of the trials of one member.
    ///
    /// # Errors
    /// See [`super::ReadOps::submit`].
    pub fn trials(
        &self,
        get: &ListEvaluationTrials,
    ) -> Result<ReadOutcome<EvaluationMemberTrials>, WorkbenchError> {
        let inspector = self.inspector()?;
        let (group, member) = (get.group.clone(), get.member.clone());
        let snapshot = self.reads.submit(
            &get.operation_id,
            digest_of(&("trials", &get.group, &get.member)),
            move || {
                let snapshot = member_of(inspector.member(group.as_str(), member.as_str()))?;
                let mut cards = Vec::new();
                let mut unlisted = 0_u32;
                for trial in &snapshot.trials {
                    match card(&inspector, group.as_str(), member.as_str(), trial) {
                        Some(card) => cards.push(card),
                        None => unlisted += 1,
                    }
                }
                Ok(EvaluationRead::Trials(Box::new(EvaluationMemberTrials {
                    member: member_summary(&group, &snapshot)?,
                    trials: cards,
                    trials_omitted: count(snapshot.trials_omitted),
                    trials_unlisted: unlisted,
                })))
            },
        )?;
        Ok(ReadOutcome {
            operation: snapshot.view,
            data: match snapshot.data {
                Some(EvaluationRead::Trials(trials)) => Some(*trials),
                _ => None,
            },
        })
    }

    /// Start or join the read of one trial's summary.
    ///
    /// # Errors
    /// See [`super::ReadOps::submit`].
    pub fn trial(
        &self,
        get: &GetEvaluationTrial,
    ) -> Result<ReadOutcome<EvaluationTrialSummary>, WorkbenchError> {
        let inspector = self.inspector()?;
        let get_in = get.clone();
        let snapshot = self.reads.submit(
            &get.operation_id,
            digest_of(&("trial", &get.group, &get.member, &get.trial)),
            move || {
                let key = TrialKey {
                    group: get_in.group.as_str(),
                    member: get_in.member.as_str(),
                    label: &get_in.trial.label,
                    index: get_in.trial.index,
                };
                let detail = match inspector.trial_detail(&key) {
                    Artifact::Present(detail) => detail,
                    Artifact::Missing => {
                        return Err(error(ErrorCode::NotFound, "unknown evaluation trial"));
                    }
                    Artifact::Problem(_) => {
                        return Err(error(
                            ErrorCode::StorageUnavailable,
                            "the evaluation trial cannot be read",
                        ));
                    }
                };
                Ok(EvaluationRead::Trial(Box::new(summary(&key, &detail))))
            },
        )?;
        Ok(ReadOutcome {
            operation: snapshot.view,
            data: match snapshot.data {
                Some(EvaluationRead::Trial(summary)) => Some(*summary),
                _ => None,
            },
        })
    }

    /// Start or join the read of one page of a trial's conversation.
    ///
    /// # Errors
    /// `InvalidRequest` for a cursor this core did not write; see [`super::ReadOps::submit`].
    pub fn transcript(
        &self,
        get: &GetEvaluationTranscript,
    ) -> Result<ReadOutcome<EvaluationTranscriptPage>, WorkbenchError> {
        let inspector = self.inspector()?;
        let cursor = match &get.after {
            Some(after) => parse_cursor(after).ok_or_else(|| {
                error(
                    ErrorCode::InvalidRequest,
                    "the transcript cursor is not one this core wrote",
                )
            })?,
            None => eval::inspection::TranscriptCursor::default(),
        };
        let get_in = get.clone();
        let snapshot = self.reads.submit(
            &get.operation_id,
            digest_of(&(
                "transcript",
                &get.group,
                &get.member,
                &get.trial,
                get.after.as_ref().map(EvaluationTranscriptCursor::as_str),
            )),
            move || {
                let key = TrialKey {
                    group: get_in.group.as_str(),
                    member: get_in.member.as_str(),
                    label: &get_in.trial.label,
                    index: get_in.trial.index,
                };
                let limits = eval::inspection::TranscriptLimits::default();
                let page =
                    inspector.trial_transcript(&key, &cursor, &limits, &|text| public_whole(text));
                transcript_page(page, &cursor)
                    .map(|page| EvaluationRead::Transcript(Box::new(page)))
            },
        )?;
        Ok(ReadOutcome {
            operation: snapshot.view,
            data: match snapshot.data {
                Some(EvaluationRead::Transcript(page)) => Some(*page),
                _ => None,
            },
        })
    }
}

fn member_of(
    member: Artifact<EvaluationMemberSnapshot>,
) -> Result<EvaluationMemberSnapshot, WorkbenchError> {
    match member {
        Artifact::Present(member) => Ok(member),
        Artifact::Missing => Err(error(ErrorCode::NotFound, "unknown evaluation member")),
        Artifact::Problem(_) => Err(error(
            ErrorCode::StorageUnavailable,
            "the evaluation member cannot be read",
        )),
    }
}

fn trial_state(state: TrialState) -> EvaluationTrialState {
    match state {
        TrialState::Queued => EvaluationTrialState::Queued,
        TrialState::Running => EvaluationTrialState::Running,
        TrialState::Finished => EvaluationTrialState::Finished,
        TrialState::Failed => EvaluationTrialState::Failed,
        TrialState::Interrupted => EvaluationTrialState::Interrupted,
        TrialState::Unavailable => EvaluationTrialState::Unavailable,
        TrialState::Unverified => EvaluationTrialState::Unverified,
    }
}

fn run_status(status: eval::driver::Status) -> EvaluationRunStatus {
    match status {
        eval::driver::Status::Completed => EvaluationRunStatus::Completed,
        eval::driver::Status::Incomplete => EvaluationRunStatus::Incomplete,
        eval::driver::Status::Failed => EvaluationRunStatus::Failed,
        eval::driver::Status::PrepareFailed => EvaluationRunStatus::PrepareFailed,
    }
}

/// The card of a trial, or `None` when its label cannot be named on the wire.
fn card(
    inspector: &EvaluationInspector,
    group: &str,
    member: &str,
    trial: &EvaluationTrialSnapshot,
) -> Option<EvaluationTrialCard> {
    if trial.index == 0 || validate_target_name("label", &trial.label).is_err() {
        return None;
    }
    let mut problems: Vec<EvaluationTrialProblem> = Vec::new();
    let mut problem = |artifact, kind: eval::inspection::ProblemKind| {
        let kind = problem_kind(kind);
        let entry = EvaluationTrialProblem { artifact, kind };
        if problems.len() < MAX_TRIAL_PROBLEMS && !problems.contains(&entry) {
            problems.push(entry);
        }
    };
    let outcome = match &trial.outcome {
        Artifact::Present(outcome) => Some(EvaluationRunLine {
            label: trial.label.clone(),
            index: trial.index,
            status: run_status(outcome.status),
            reason: first_line(&outcome.reason, MAX_CARD_REASON_BYTES),
            user_turns: outcome.user_turns,
            tokens: outcome.tokens,
            tool_calls: outcome.tool_calls,
            elapsed_ms: outcome.elapsed_ms,
            denied_requests: count(outcome.denied_requests),
            pushed_refs: count(outcome.pushed_refs),
            verification_passed: outcome.verification_passed,
        }),
        Artifact::Missing => None,
        Artifact::Problem(found) => {
            problem(EvaluationTrialArtifact::Outcome, found.kind);
            None
        }
    };
    match &trial.artifacts {
        Some(Artifact::Problem(found)) => problem(EvaluationTrialArtifact::Directory, found.kind),
        Some(Artifact::Present(files)) => {
            for (artifact, file) in [
                (EvaluationTrialArtifact::Database, &files.database),
                (EvaluationTrialArtifact::Diff, &files.diff),
                (EvaluationTrialArtifact::Conversation, &files.conversation),
            ] {
                if let FileState::Rejected(kind) = file.state {
                    problem(artifact, kind);
                }
            }
        }
        Some(Artifact::Missing) | None => {}
    }
    let tokens = match (&outcome, trial.state) {
        (Some(line), _) => Some(line.tokens),
        (None, TrialState::Running) => {
            let key = TrialKey {
                group,
                member,
                label: &trial.label,
                index: trial.index,
            };
            match inspector.trial_tokens(&key) {
                Artifact::Present(tokens) => Some(tokens),
                // Not readable yet: the next read decides again.
                Artifact::Missing => None,
                Artifact::Problem(found) => {
                    problem(EvaluationTrialArtifact::Database, found.kind);
                    None
                }
            }
        }
        (None, _) => None,
    };
    Some(EvaluationTrialCard {
        trial: EvaluationTrialRef {
            label: trial.label.clone(),
            index: trial.index,
        },
        state: trial_state(trial.state),
        started_at: trial
            .started_at
            .as_deref()
            .map(|at| first_line(at, MAX_TRIAL_TIME_BYTES)),
        finished_at: trial
            .finished_at
            .as_deref()
            .map(|at| first_line(at, MAX_TRIAL_TIME_BYTES)),
        outcome,
        tokens,
        problems,
    })
}

fn presence_of<T>(artifact: &Artifact<T>) -> (ArtifactPresence, Option<EvaluationProblemKind>) {
    match artifact {
        Artifact::Present(_) => (ArtifactPresence::Present, None),
        Artifact::Missing => (ArtifactPresence::Missing, None),
        Artifact::Problem(found) => (ArtifactPresence::Problem, Some(problem_kind(found.kind))),
    }
}

fn changed_file(file: &ChangedFile) -> EvaluationChangedFile {
    let path = public_text(&file.path, MAX_CHANGED_PATH_BYTES);
    // A path that masking or the cut changed is no longer the path the diff names.
    let path_exact = file.path_exact && path == file.path;
    EvaluationChangedFile {
        path: if path.is_empty() {
            "?".to_owned()
        } else {
            path
        },
        path_exact,
        added: file.added,
        removed: file.removed,
        binary: file.binary,
    }
}

fn changed_files(diff: &Artifact<DiffSummary>) -> (Vec<EvaluationChangedFile>, u32, bool) {
    match diff {
        Artifact::Present(diff) => {
            let files: Vec<_> = diff
                .files
                .iter()
                .take(MAX_CHANGED_FILES)
                .map(changed_file)
                .collect();
            let omitted = diff.omitted + diff.files.len().saturating_sub(files.len());
            (files, count(omitted), diff.complete)
        }
        _ => (Vec::new(), 0, false),
    }
}

fn summary(key: &TrialKey<'_>, detail: &eval::inspection::TrialDetail) -> EvaluationTrialSummary {
    let (outcome, outcome_problem) = presence_of(&detail.outcome);
    let (diff, diff_problem) = presence_of(&detail.diff);
    let (changed, omitted, complete) = changed_files(&detail.diff);
    let (mut report, mut report_problem) = presence_of(&detail.reported);
    let reported = match &detail.reported {
        Artifact::Present(Some(run)) => {
            let checks = run.checks.as_ref().map(|grading| {
                let tally = |wanted| {
                    count(
                        grading
                            .results
                            .iter()
                            .filter(|result| result.verdict == wanted)
                            .count(),
                    )
                };
                EvaluationCheckTally {
                    passed: tally(eval::checks::Verdict::Pass),
                    failed: tally(eval::checks::Verdict::Fail),
                    indeterminate: tally(eval::checks::Verdict::Indeterminate),
                    replay_valid: grading.validity.valid,
                }
            });
            Some(EvaluationTrialReported {
                // Float to whole micro-dollars; a cost is never negative or beyond what a u64 holds.
                cost_micro_usd: (run.cost.usd.max(0.0) * 1_000_000.0).round() as u64,
                cost_complete: run.cost.is_complete(),
                checks,
                external_dependencies: run
                    .external_dependencies
                    .iter()
                    .take(MAX_TRIAL_LIST)
                    .map(|item| public_text(item, DENIED_TEXT_BYTES))
                    .collect(),
                external_omitted: count(
                    run.external_dependencies
                        .len()
                        .saturating_sub(MAX_TRIAL_LIST),
                ),
            })
        }
        Artifact::Present(None) => {
            // The report has no line for this trial: as far as this trial goes, it is not there.
            report = ArtifactPresence::Missing;
            report_problem = None;
            None
        }
        _ => None,
    };
    let result = detail
        .outcome
        .present()
        .map(|outcome| EvaluationTrialResult {
            line: EvaluationRunLine {
                label: key.label.to_owned(),
                index: key.index,
                status: run_status(outcome.status),
                reason: first_line(&outcome.reason, MAX_CARD_REASON_BYTES),
                user_turns: outcome.user_turns,
                tokens: outcome.tokens,
                tool_calls: outcome.tool_calls,
                elapsed_ms: outcome.elapsed_ms,
                denied_requests: count(outcome.denied_requests.len()),
                pushed_refs: count(outcome.pushed_refs.len()),
                verification_passed: outcome.verification.as_ref().map(|check| check.passed),
            },
            denied: outcome
                .denied_requests
                .iter()
                .take(MAX_TRIAL_LIST)
                .map(|denied| EvaluationDeniedRequest {
                    tool: first_line(&denied.tool, MAX_TRANSCRIPT_TOOL_BYTES),
                    input: public_text(&denied.input, DENIED_TEXT_BYTES),
                    reason: public_text(&denied.reason, DENIED_TEXT_BYTES),
                })
                .collect(),
            denied_omitted: count(outcome.denied_requests.len().saturating_sub(MAX_TRIAL_LIST)),
            pushed: outcome
                .pushed_refs
                .iter()
                .take(MAX_TRIAL_LIST)
                .map(|change| first_line(&change.name, 256))
                .collect(),
            pushed_omitted: count(outcome.pushed_refs.len().saturating_sub(MAX_TRIAL_LIST)),
            verification: outcome
                .verification
                .as_ref()
                .map(|check| EvaluationVerification {
                    command: public_text(&check.command, VERIFY_COMMAND_BYTES),
                    passed: check.passed,
                    exit_code: check.exit_code,
                    timed_out: check.timed_out,
                    elapsed_ms: check.elapsed_ms,
                    stdout_tail: public_text(&check.stdout_tail, VERIFY_TAIL_BYTES),
                    stderr_tail: public_text(&check.stderr_tail, VERIFY_TAIL_BYTES),
                    error: check
                        .error
                        .as_deref()
                        .map(|text| first_line(text, MAX_NOTICE_TEXT_BYTES)),
                }),
        });
    EvaluationTrialSummary {
        outcome,
        outcome_problem,
        result,
        diff,
        diff_problem,
        changed_files: changed,
        changed_files_omitted: omitted,
        changed_files_complete: complete,
        report,
        report_problem,
        reported,
    }
}

/// `v1:<after>:<skip>:<root or _>`.
fn parse_cursor(cursor: &EvaluationTranscriptCursor) -> Option<eval::inspection::TranscriptCursor> {
    let mut parts = cursor.as_str().splitn(4, ':');
    if parts.next()? != CURSOR_TAG {
        return None;
    }
    let after: i64 = parts.next()?.parse().ok()?;
    let skip: u64 = parts.next()?.parse().ok()?;
    let root = parts.next()?;
    if after < 0 || root.is_empty() {
        return None;
    }
    Some(eval::inspection::TranscriptCursor {
        after,
        skip,
        root: (root != "_").then(|| root.to_owned()),
    })
}

fn write_cursor(
    after: i64,
    skip: u64,
    root: Option<&str>,
) -> Result<EvaluationTranscriptCursor, WorkbenchError> {
    // A root the cursor's alphabet cannot spell is found again from the events.
    let root = root
        .filter(|root| {
            !root.is_empty()
                && root
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
        .unwrap_or("_");
    EvaluationTranscriptCursor::new(format!("{CURSOR_TAG}:{after}:{skip}:{root}")).map_err(|_| {
        error(
            ErrorCode::Internal,
            "a transcript cursor does not fit the wire",
        )
    })
}

fn transcript_page(
    page: Artifact<eval::inspection::TranscriptPage>,
    asked: &eval::inspection::TranscriptCursor,
) -> Result<EvaluationTranscriptPage, WorkbenchError> {
    let again = || write_cursor(asked.after, asked.skip, asked.root.as_deref());
    match page {
        Artifact::Present(page) => {
            let entries = page
                .entries
                .into_iter()
                .map(|entry| EvaluationTranscriptEntry {
                    row: u64::try_from(entry.row).unwrap_or(0),
                    offset: u32::try_from(entry.offset).unwrap_or(u32::MAX),
                    kind: match entry.kind {
                        eval::inspection::RowKind::User => EvaluationTranscriptKind::User,
                        eval::inspection::RowKind::Assistant => EvaluationTranscriptKind::Assistant,
                        eval::inspection::RowKind::Tool => EvaluationTranscriptKind::Tool,
                    },
                    final_result: entry.final_result,
                    tool: entry.tool.map(|tool| {
                        let line = first_line(&tool, MAX_TRANSCRIPT_TOOL_BYTES);
                        if line.is_empty() {
                            "tool".to_owned()
                        } else {
                            line
                        }
                    }),
                    text: entry.text,
                    continues: entry.continues,
                    cut_bytes: entry.cut_bytes,
                    answer_to: entry.answer_to.map(|answer| {
                        let question = first_line(&answer.question, 128);
                        EvaluationAnswerRef {
                            question: if question.is_empty() {
                                "_".to_owned()
                            } else {
                                question
                            },
                            heading: first_line(&answer.heading, MAX_ANSWER_HEADING_BYTES),
                        }
                    }),
                })
                .collect();
            Ok(EvaluationTranscriptPage {
                presence: ArtifactPresence::Present,
                problem: None,
                entries,
                next: write_cursor(page.next_after, page.next_skip, page.root.as_deref())?,
                more: page.more,
            })
        }
        Artifact::Missing => Ok(EvaluationTranscriptPage {
            presence: ArtifactPresence::Missing,
            problem: None,
            entries: Vec::new(),
            next: again()?,
            more: false,
        }),
        Artifact::Problem(ArtifactProblem { kind, .. }) => Ok(EvaluationTranscriptPage {
            presence: ArtifactPresence::Problem,
            problem: Some(problem_kind(kind)),
            entries: Vec::new(),
            next: again()?,
            more: false,
        }),
    }
}

/// The wire form of a thread lookup. A failed lookup is `Unavailable`, never `NotRecorded`: the
/// run's row may well be there.
pub(super) fn thread_lookup(found: Result<Option<String>, impl Sized>) -> EvaluationNoticeThread {
    match found {
        Ok(Some(thread)) => ThreadId::new(thread)
            .map_or(EvaluationNoticeThread::Unavailable, |thread| {
                EvaluationNoticeThread::Found { thread }
            }),
        Ok(None) => EvaluationNoticeThread::NotRecorded,
        Err(_) => EvaluationNoticeThread::Unavailable,
    }
}

/// Looks the thread of `run` up in the event database, read-only.
fn thread_of_run(database: Option<&Path>, run: &str) -> EvaluationNoticeThread {
    let Some(path) = database else {
        return EvaluationNoticeThread::Unavailable;
    };
    match storage::Database::open_read_only(path) {
        Ok(db) => thread_lookup(db.resolve_thread_of_run(run)),
        Err(_) => EvaluationNoticeThread::Unavailable,
    }
}

/// The notice of a group as the wire carries it. `lookup` finds the thread of a run; it only runs
/// for a notice that names a run.
pub(super) fn group_notice(
    text: &str,
    lookup: &dyn Fn(&str) -> EvaluationNoticeThread,
) -> EvaluationGroupNotice {
    let unrecognized = || EvaluationGroupNotice::Unrecognized {
        text: first_line(text, MAX_NOTICE_TEXT_BYTES),
    };
    match parse_notice(text) {
        NoticeOutcome::Delivered { run } => {
            if run.len() > 128 || run.chars().any(char::is_control) {
                return unrecognized();
            }
            let thread = lookup(&run);
            EvaluationGroupNotice::Delivered { run, thread }
        }
        NoticeOutcome::HostStopped => EvaluationGroupNotice::HostStopped,
        NoticeOutcome::NotDelivered { reason } => EvaluationGroupNotice::NotDelivered {
            reason: first_line(&reason, MAX_NOTICE_TEXT_BYTES),
        },
        NoticeOutcome::Unrecognized { .. } => unrecognized(),
    }
}

impl EvaluationArea {
    /// The detail of a group with its notice made structured.
    pub(super) fn group_notice_of(
        database: Option<std::path::PathBuf>,
        text: &str,
    ) -> EvaluationGroupNotice {
        group_notice(text, &|run| thread_of_run(database.as_deref(), run))
    }
}
