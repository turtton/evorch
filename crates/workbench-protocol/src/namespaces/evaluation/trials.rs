//! The trials of an evaluation member: the card of each trial, one trial's summary and its
//! conversation, and the structured completion notice of a group.
//!
//! Every text a core puts here is bounded and has its secrets masked before the bound cuts it; the
//! bounds are checked by `validate`, and the largest reply of each kind stays well below
//! [`DEFAULT_FRAME_BYTES`](crate::limits::DEFAULT_FRAME_BYTES) (see the tests).
use super::{EvaluationMemberSummary, EvaluationProblemKind, EvaluationRunLine};
use crate::{
    ids::{EvaluationGroupId, EvaluationMemberId, OperationId, ThreadId},
    limits::{MAX_ID_BYTES, MAX_NAME_BYTES, MAX_TITLE_BYTES},
    management::ArtifactPresence,
    validation::{ValidationError, check_bytes, check_count, check_line, check_text},
};
use serde::{Deserialize, Serialize};

/// Trials one member card list holds at most (the inspector's own bound).
pub const MAX_EVALUATION_TRIALS: usize = 256;
/// Problems one trial card names at most: one per artifact.
pub const MAX_TRIAL_PROBLEMS: usize = 5;
/// Longest outcome reason a card carries, in bytes.
pub const MAX_CARD_REASON_BYTES: usize = 256;
/// Longest timestamp, in bytes.
pub const MAX_TRIAL_TIME_BYTES: usize = 128;
/// Denied requests, pushed refs and external dependencies one summary lists at most.
pub const MAX_TRIAL_LIST: usize = 16;
/// Files one summary lists at most.
pub const MAX_CHANGED_FILES: usize = 100;
/// Longest path of a changed file, in bytes.
pub const MAX_CHANGED_PATH_BYTES: usize = 512;
/// Entries one transcript page holds at most.
pub const MAX_TRANSCRIPT_ENTRIES: usize = 64;
/// Bytes of text of a user or assistant entry at most.
pub const MAX_TRANSCRIPT_TEXT_BYTES: usize = 16 * 1024;
/// Bytes of text of a tool entry at most.
pub const MAX_TRANSCRIPT_TOOL_TEXT_BYTES: usize = 1024;
/// Bytes of text of one whole transcript page at most.
pub const MAX_TRANSCRIPT_PAGE_BYTES: usize = 128 * 1024;
/// Longest tool name of a transcript entry, in bytes.
pub const MAX_TRANSCRIPT_TOOL_BYTES: usize = 128;
/// Longest transcript cursor, in bytes.
pub const MAX_TRANSCRIPT_CURSOR_BYTES: usize = 256;
/// Longest heading of the question an answer belongs to, in bytes.
pub const MAX_ANSWER_HEADING_BYTES: usize = 256;
/// Longest notice reason or unrecognized notice text, in bytes.
pub const MAX_NOTICE_TEXT_BYTES: usize = MAX_TITLE_BYTES;

/// One trial of a member: the configuration it ran and its number among that configuration's repeats.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationTrialRef {
    pub label: String,
    /// 1-based.
    pub index: u32,
}

impl EvaluationTrialRef {
    pub fn validate(&self) -> Result<(), ValidationError> {
        super::validate_target_name("label", &self.label)?;
        if self.index == 0 {
            return Err(ValidationError::OutOfRange {
                field: "index",
                reason: "trials are numbered from 1",
            });
        }
        Ok(())
    }
}

/// Where to continue reading a transcript. Its content is the core's: a client keeps it as it
/// got it and sends it back.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EvaluationTranscriptCursor(String);

impl EvaluationTranscriptCursor {
    /// # Errors
    /// The text is empty, longer than [`MAX_TRANSCRIPT_CURSOR_BYTES`] or has a character other
    /// than ASCII letters, digits, `:`, `_` and `-`.
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        check_bytes("cursor", &value, MAX_TRANSCRIPT_CURSOR_BYTES, false)?;
        if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
        {
            return Err(ValidationError::InvalidChars { field: "cursor" });
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for EvaluationTranscriptCursor {
    type Error = ValidationError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<EvaluationTranscriptCursor> for String {
    fn from(value: EvaluationTranscriptCursor) -> Self {
        value.0
    }
}

/// Read the trial cards of one member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListEvaluationTrials {
    pub operation_id: OperationId,
    pub group: EvaluationGroupId,
    pub member: EvaluationMemberId,
}

/// Read the summary of one trial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetEvaluationTrial {
    pub operation_id: OperationId,
    pub group: EvaluationGroupId,
    pub member: EvaluationMemberId,
    pub trial: EvaluationTrialRef,
}

/// Read one page of a trial's conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetEvaluationTranscript {
    pub operation_id: OperationId,
    pub group: EvaluationGroupId,
    pub member: EvaluationMemberId,
    pub trial: EvaluationTrialRef,
    /// Where the previous page ended; the start when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<EvaluationTranscriptCursor>,
}

/// Where a trial stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationTrialState {
    Queued,
    Running,
    Finished,
    Failed,
    Interrupted,
    Unavailable,
    Unverified,
}

/// The files of a trial that can be unusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationTrialArtifact {
    Directory,
    Outcome,
    Conversation,
    Database,
    Diff,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationTrialProblem {
    pub artifact: EvaluationTrialArtifact,
    pub kind: EvaluationProblemKind,
}

/// One trial in a member's list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationTrialCard {
    pub trial: EvaluationTrialRef,
    pub state: EvaluationTrialState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// What `outcome.json` says; present for a trial that ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<EvaluationRunLine>,
    /// Tokens the trial's agent used: the outcome's for a trial that ended, the ledger's so far
    /// for one that runs (up to a minute behind), absent when they cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// Files of the trial that were there and unusable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<EvaluationTrialProblem>,
}

impl EvaluationTrialCard {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.trial.validate()?;
        for time in [&self.started_at, &self.finished_at].into_iter().flatten() {
            check_line("timestamp", time, MAX_TRIAL_TIME_BYTES, true)?;
        }
        if let Some(line) = &self.outcome {
            line.validate()?;
            check_bytes("reason", &line.reason, MAX_CARD_REASON_BYTES, true)?;
        }
        check_count("problems", self.problems.len(), MAX_TRIAL_PROBLEMS)
    }
}

/// The trials of one member, in plan order, with the member read again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationMemberTrials {
    /// The member as of this read. A client decides from it whether to read again.
    pub member: EvaluationMemberSummary,
    pub trials: Vec<EvaluationTrialCard>,
    /// Trials beyond the cards listed (the core's own bound).
    pub trials_omitted: u32,
    /// Trials whose label cannot be named on the wire.
    pub trials_unlisted: u32,
}

impl EvaluationMemberTrials {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.member.validate()?;
        check_count("trials", self.trials.len(), MAX_EVALUATION_TRIALS)?;
        self.trials
            .iter()
            .try_for_each(EvaluationTrialCard::validate)
    }
}

/// A request the trial's replay was not allowed to make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationDeniedRequest {
    pub tool: String,
    pub input: String,
    pub reason: String,
}

/// The verify command of a trial and how it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationVerification {
    pub command: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub stdout_tail: String,
    pub stderr_tail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What a trial's `outcome.json` says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationTrialResult {
    pub line: EvaluationRunLine,
    pub denied: Vec<EvaluationDeniedRequest>,
    pub denied_omitted: u32,
    pub pushed: Vec<String>,
    pub pushed_omitted: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<EvaluationVerification>,
}

/// A file a trial changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationChangedFile {
    pub path: String,
    /// `false` when `path` is the start of the diff's header line, because no path could be read.
    pub path_exact: bool,
    /// `None` for a binary file and for one whose counts could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<u32>,
    pub binary: bool,
}

/// How a trial's checks came out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationCheckTally {
    pub passed: u32,
    pub failed: u32,
    pub indeterminate: u32,
    pub replay_valid: bool,
}

/// What the member's report says of a trial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationTrialReported {
    pub cost_micro_usd: u64,
    pub cost_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<EvaluationCheckTally>,
    pub external_dependencies: Vec<String>,
    pub external_omitted: u32,
}

/// One trial in full: what it left, and what the report says of it. Each artifact is
/// there, missing or unusable on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationTrialSummary {
    pub outcome: ArtifactPresence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_problem: Option<EvaluationProblemKind>,
    /// Present exactly when `outcome` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<EvaluationTrialResult>,
    pub diff: ArtifactPresence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_problem: Option<EvaluationProblemKind>,
    pub changed_files: Vec<EvaluationChangedFile>,
    pub changed_files_omitted: u32,
    /// Every changed file is listed with its counts and the diff was read whole.
    pub changed_files_complete: bool,
    pub report: ArtifactPresence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_problem: Option<EvaluationProblemKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported: Option<EvaluationTrialReported>,
}

fn check_problem(
    presence: ArtifactPresence,
    problem: Option<EvaluationProblemKind>,
) -> Result<(), ValidationError> {
    if problem.is_some() != (presence == ArtifactPresence::Problem) {
        return Err(ValidationError::Inconsistent {
            field: "problem",
            reason: "a problem is named exactly when the artifact is a problem",
        });
    }
    Ok(())
}

impl EvaluationTrialSummary {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_problem(self.outcome, self.outcome_problem)?;
        check_problem(self.diff, self.diff_problem)?;
        check_problem(self.report, self.report_problem)?;
        if self.result.is_some() != (self.outcome == ArtifactPresence::Present) {
            return Err(ValidationError::Inconsistent {
                field: "result",
                reason: "a result is carried exactly when the outcome is present",
            });
        }
        if self.reported.is_some() && self.report != ArtifactPresence::Present {
            return Err(ValidationError::Inconsistent {
                field: "reported",
                reason: "only a present report carries a line",
            });
        }
        if let Some(result) = &self.result {
            result.line.validate()?;
            check_count("denied", result.denied.len(), MAX_TRIAL_LIST)?;
            for denied in &result.denied {
                check_line("tool", &denied.tool, MAX_TRANSCRIPT_TOOL_BYTES, true)?;
                check_text("input", &denied.input, 512, true)?;
                check_text("reason", &denied.reason, 512, true)?;
            }
            check_count("pushed", result.pushed.len(), MAX_TRIAL_LIST)?;
            for name in &result.pushed {
                check_line("pushed", name, MAX_NAME_BYTES, true)?;
            }
            if let Some(verification) = &result.verification {
                check_text("command", &verification.command, 4096, true)?;
                check_text("stdout_tail", &verification.stdout_tail, 8192, true)?;
                check_text("stderr_tail", &verification.stderr_tail, 8192, true)?;
                if let Some(error) = &verification.error {
                    check_text("error", error, MAX_TITLE_BYTES, true)?;
                }
            }
        }
        check_count("changed_files", self.changed_files.len(), MAX_CHANGED_FILES)?;
        for file in &self.changed_files {
            check_text("path", &file.path, MAX_CHANGED_PATH_BYTES, false)?;
        }
        if let Some(reported) = &self.reported {
            check_count(
                "external_dependencies",
                reported.external_dependencies.len(),
                MAX_TRIAL_LIST,
            )?;
            for item in &reported.external_dependencies {
                check_text("external_dependencies", item, 512, true)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationTranscriptKind {
    User,
    Assistant,
    Tool,
}

/// The question an answer belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationAnswerRef {
    pub question: String,
    pub heading: String,
}

/// A piece of one row of a conversation. A long row arrives as several entries with the same
/// `row`, in order of `offset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationTranscriptEntry {
    /// The first event of the row; the same for every entry of the row.
    pub row: u64,
    /// Where `text` starts in the row's text, in bytes.
    pub offset: u32,
    pub kind: EvaluationTranscriptKind,
    /// The text is the final report of the run, not one of its responses.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub final_result: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub text: String,
    /// The next entry (possibly on the next page) continues this row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continues: bool,
    /// Bytes of a very large row that are not shown (set on its last entry).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cut_bytes: u64,
    /// The question this entry answers, for an answer the user gave.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_to: Option<EvaluationAnswerRef>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl EvaluationTranscriptEntry {
    fn validate(&self) -> Result<(), ValidationError> {
        let limit = match self.kind {
            EvaluationTranscriptKind::Tool => MAX_TRANSCRIPT_TOOL_TEXT_BYTES,
            _ => MAX_TRANSCRIPT_TEXT_BYTES,
        };
        check_text("text", &self.text, limit, true)?;
        if let Some(tool) = &self.tool {
            check_line("tool", tool, MAX_TRANSCRIPT_TOOL_BYTES, false)?;
        }
        if let Some(answer) = &self.answer_to {
            check_line("question", &answer.question, MAX_ID_BYTES, false)?;
            check_line("heading", &answer.heading, MAX_ANSWER_HEADING_BYTES, true)?;
        }
        Ok(())
    }
}

/// One page of a trial's conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationTranscriptPage {
    /// `Missing` while the trial's database cannot be read yet or is not there.
    pub presence: ArtifactPresence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<EvaluationProblemKind>,
    pub entries: Vec<EvaluationTranscriptEntry>,
    /// Where to read the next page from, whether or not it holds anything yet.
    pub next: EvaluationTranscriptCursor,
    /// More can be read right now. `false` is not the end: a running trial may add more.
    pub more: bool,
}

impl EvaluationTranscriptPage {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_problem(self.presence, self.problem)?;
        if self.presence != ArtifactPresence::Present && (!self.entries.is_empty() || self.more) {
            return Err(ValidationError::Inconsistent {
                field: "entries",
                reason: "only a readable conversation has entries",
            });
        }
        check_count("entries", self.entries.len(), MAX_TRANSCRIPT_ENTRIES)?;
        let mut bytes = 0_usize;
        let mut previous: Option<(u64, u32)> = None;
        for entry in &self.entries {
            entry.validate()?;
            bytes = bytes.saturating_add(entry.text.len());
            let here = (entry.row, entry.offset);
            if previous.is_some_and(|before| here <= before) {
                return Err(ValidationError::Inconsistent {
                    field: "entries",
                    reason: "entries must move forward through the rows",
                });
            }
            previous = Some(here);
        }
        check_count("text", bytes, MAX_TRANSCRIPT_PAGE_BYTES)
    }
}

/// Where a notice's run lives, for opening it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvaluationNoticeThread {
    Found {
        thread: ThreadId,
    },
    /// The lookup worked and the run has no row: its thread is not recorded.
    NotRecorded,
    /// The database could not be opened or the lookup failed.
    Unavailable,
}

/// What became of a group's completion notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvaluationGroupNotice {
    Delivered {
        run: String,
        thread: EvaluationNoticeThread,
    },
    /// evorch stopped before it could deliver the notice.
    HostStopped,
    NotDelivered {
        reason: String,
    },
    /// A record that is none of the sentences the Evaluator writes.
    Unrecognized {
        text: String,
    },
}

impl EvaluationGroupNotice {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Delivered { run, .. } => check_line("run", run, MAX_ID_BYTES, false),
            Self::HostStopped => Ok(()),
            Self::NotDelivered { reason } => {
                check_text("reason", reason, MAX_NOTICE_TEXT_BYTES, true)
            }
            Self::Unrecognized { text } => check_text("text", text, MAX_NOTICE_TEXT_BYTES, true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{limits::DEFAULT_FRAME_BYTES, namespaces::diagnostics::ReadOutcome};
    use serde_json::json;

    /// A character that JSON escapes to two bytes and a bounded text still allows.
    fn worst(bytes: usize) -> String {
        "\n".repeat(bytes)
    }

    fn outcome<T: Serialize + serde::de::DeserializeOwned>(data: T) -> ReadOutcome<T> {
        serde_json::from_value(json!({
            "operation": {"operation_id": "op-1", "state": {"type": "ready"}, "revision": "1"},
            "data": serde_json::to_value(data).unwrap(),
        }))
        .unwrap()
    }

    fn line() -> EvaluationRunLine {
        serde_json::from_value(json!({
            "label": "x".repeat(MAX_NAME_BYTES), "index": 1, "status": "completed",
            "reason": worst(MAX_CARD_REASON_BYTES),
            "user_turns": 1, "tokens": 1, "tool_calls": 1, "elapsed_ms": 1,
            "denied_requests": 1, "pushed_refs": 1,
        }))
        .unwrap()
    }

    fn member() -> EvaluationMemberSummary {
        serde_json::from_value(json!({
            "member": "m".repeat(MAX_NAME_BYTES.min(128)), "index": 1,
            "thread_id": "t".repeat(MAX_NAME_BYTES), "phase": "running_trials",
            "trials": {"planned": 1, "queued": 1, "running": 1, "finished": 1,
                       "failed": 1, "interrupted": 1, "unavailable": 1, "unverified": 1},
            "report": {"group": "g", "member": "m", "kind": "report", "presence": "missing"},
            "replay": {"group": "g", "member": "m", "kind": "replay", "presence": "missing"},
            "failure": worst(MAX_TITLE_BYTES), "problems": 1,
        }))
        .unwrap()
    }

    fn assert_fits<T: Serialize>(what: &str, value: &T) {
        let bytes = serde_json::to_vec(value).unwrap().len();
        assert!(
            bytes < DEFAULT_FRAME_BYTES as usize,
            "{what} is {bytes} bytes"
        );
    }

    #[test]
    fn the_largest_card_list_fits_a_frame() {
        // Given: the most cards, each filled to every bound.
        let card = EvaluationTrialCard {
            trial: EvaluationTrialRef {
                label: "l".repeat(MAX_NAME_BYTES),
                index: u32::MAX,
            },
            state: EvaluationTrialState::Finished,
            started_at: Some("s".repeat(MAX_TRIAL_TIME_BYTES)),
            finished_at: Some("f".repeat(MAX_TRIAL_TIME_BYTES)),
            outcome: Some(line()),
            tokens: Some(u64::MAX),
            problems: [EvaluationTrialArtifact::Directory; MAX_TRIAL_PROBLEMS]
                .map(|artifact| EvaluationTrialProblem {
                    artifact,
                    kind: EvaluationProblemKind::UnsafePath,
                })
                .to_vec(),
        };
        let list = EvaluationMemberTrials {
            member: member(),
            trials: vec![card; MAX_EVALUATION_TRIALS],
            trials_omitted: u32::MAX,
            trials_unlisted: u32::MAX,
        };

        // When / Then: it is valid and a frame holds it.
        assert!(list.validate().is_ok());
        assert_fits("trial list", &outcome(list));
    }

    #[test]
    fn the_largest_summary_fits_a_frame() {
        // Given: a summary with every list and text at its bound.
        let summary = EvaluationTrialSummary {
            outcome: ArtifactPresence::Present,
            outcome_problem: None,
            result: Some(EvaluationTrialResult {
                line: line(),
                denied: vec![
                    EvaluationDeniedRequest {
                        tool: "t".repeat(MAX_TRANSCRIPT_TOOL_BYTES),
                        input: worst(512),
                        reason: worst(512),
                    };
                    MAX_TRIAL_LIST
                ],
                denied_omitted: u32::MAX,
                pushed: vec!["p".repeat(MAX_NAME_BYTES); MAX_TRIAL_LIST],
                pushed_omitted: u32::MAX,
                verification: Some(EvaluationVerification {
                    command: worst(4096),
                    passed: false,
                    exit_code: Some(i32::MIN),
                    timed_out: true,
                    elapsed_ms: u64::MAX,
                    stdout_tail: worst(8192),
                    stderr_tail: worst(8192),
                    error: Some(worst(MAX_TITLE_BYTES)),
                }),
            }),
            diff: ArtifactPresence::Present,
            diff_problem: None,
            changed_files: vec![
                EvaluationChangedFile {
                    path: worst(MAX_CHANGED_PATH_BYTES),
                    path_exact: false,
                    added: Some(u32::MAX),
                    removed: Some(u32::MAX),
                    binary: false,
                };
                MAX_CHANGED_FILES
            ],
            changed_files_omitted: u32::MAX,
            changed_files_complete: false,
            report: ArtifactPresence::Present,
            report_problem: None,
            reported: Some(EvaluationTrialReported {
                cost_micro_usd: u64::MAX,
                cost_complete: true,
                checks: Some(EvaluationCheckTally {
                    passed: u32::MAX,
                    failed: u32::MAX,
                    indeterminate: u32::MAX,
                    replay_valid: true,
                }),
                external_dependencies: vec![worst(512); MAX_TRIAL_LIST],
                external_omitted: u32::MAX,
            }),
        };

        // When / Then
        assert!(summary.validate().is_ok());
        assert_fits("trial summary", &outcome(summary));
    }

    #[test]
    fn the_largest_transcript_page_fits_a_frame() {
        // Given: the most entries with the most text, an answer's labels at their bounds.
        let entry = |row: u64| EvaluationTranscriptEntry {
            row,
            offset: u32::MAX,
            kind: EvaluationTranscriptKind::User,
            final_result: true,
            tool: Some("t".repeat(MAX_TRANSCRIPT_TOOL_BYTES)),
            text: worst(MAX_TRANSCRIPT_PAGE_BYTES / MAX_TRANSCRIPT_ENTRIES),
            continues: true,
            cut_bytes: u64::MAX,
            answer_to: Some(EvaluationAnswerRef {
                question: "q".repeat(MAX_ID_BYTES),
                heading: "h".repeat(MAX_ANSWER_HEADING_BYTES),
            }),
        };
        let page = EvaluationTranscriptPage {
            presence: ArtifactPresence::Present,
            problem: None,
            entries: (0..MAX_TRANSCRIPT_ENTRIES as u64).map(entry).collect(),
            next: EvaluationTranscriptCursor::new("v1:".to_owned() + &"9".repeat(100)).unwrap(),
            more: true,
        };

        // When / Then
        assert!(page.validate().is_ok());
        assert_fits("transcript page", &outcome(page));
    }

    #[test]
    fn a_transcript_page_that_does_not_move_forward_or_overflows_is_refused() {
        let entry = |row, offset, text: &str| EvaluationTranscriptEntry {
            row,
            offset,
            kind: EvaluationTranscriptKind::Assistant,
            final_result: false,
            tool: None,
            text: text.to_owned(),
            continues: false,
            cut_bytes: 0,
            answer_to: None,
        };
        let page = |entries| EvaluationTranscriptPage {
            presence: ArtifactPresence::Present,
            problem: None,
            entries,
            next: EvaluationTranscriptCursor::new("v1:1:0:_").unwrap(),
            more: false,
        };
        assert!(
            page(vec![entry(1, 0, "a"), entry(1, 1, "b"), entry(2, 0, "c")])
                .validate()
                .is_ok()
        );
        assert!(
            page(vec![entry(2, 0, "a"), entry(1, 0, "b")])
                .validate()
                .is_err()
        );
        assert!(
            page(vec![entry(1, 0, "a"), entry(1, 0, "b")])
                .validate()
                .is_err()
        );
        let big = "x".repeat(MAX_TRANSCRIPT_TEXT_BYTES);
        let over = (0..9).map(|row| entry(row, 0, &big)).collect();
        assert!(page(over).validate().is_err());
    }

    #[test]
    fn a_cursor_takes_only_the_characters_the_core_writes() {
        assert!(EvaluationTranscriptCursor::new("v1:12:0:run-1").is_ok());
        assert!(EvaluationTranscriptCursor::new("").is_err());
        assert!(EvaluationTranscriptCursor::new("v1 12").is_err());
        assert!(
            EvaluationTranscriptCursor::new("x".repeat(MAX_TRANSCRIPT_CURSOR_BYTES + 1)).is_err()
        );
    }

    #[test]
    fn a_notice_found_or_not_is_told_apart_on_the_wire() {
        let found: EvaluationGroupNotice = serde_json::from_value(json!({
            "kind": "delivered", "run": "run-1",
            "thread": {"kind": "found", "thread": "thread-1"}
        }))
        .unwrap();
        assert!(found.validate().is_ok());
        for kind in ["not_recorded", "unavailable"] {
            let notice: EvaluationGroupNotice = serde_json::from_value(
                json!({"kind": "delivered", "run": "run-1", "thread": {"kind": kind}}),
            )
            .unwrap();
            assert!(notice.validate().is_ok());
            assert_ne!(notice, found);
        }
        assert!(
            EvaluationGroupNotice::Unrecognized {
                text: "x".repeat(MAX_NOTICE_TEXT_BYTES + 1)
            }
            .validate()
            .is_err()
        );
    }
}
