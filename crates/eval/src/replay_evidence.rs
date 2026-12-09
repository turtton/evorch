//! What a replay leaves for the Evaluator to read without its conversation: the
//! root run's final report and a typed account of its shell executions.
//!
//! The record is written once per replay, next to its other files, with every
//! string protected before it is stored. The Evaluator reads it through
//! `eval_report` in bounded pages, so neither the report nor the shell history
//! ever has to be read from the conversation file.

use std::io::Read as _;

use event_bus::Event;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::driver::{FinalOutput, FinalSource, Status};
use crate::output::PinnedDir;
use crate::safe;
use crate::shell_evidence::{self, Execution, ExecutionStatus, TerminalVia};

/// The file name inside a run directory.
pub const FILE: &str = "replay-evidence.json";
/// The version of this file's layout.
pub const SCHEMA: u32 = 1;
/// The most protected report bytes stored.
pub const FINAL_STORE_BYTES: usize = 64 * 1024;
/// The most bytes the whole file takes once serialized.
pub const FILE_MAX_BYTES: usize = 1024 * 1024;
/// The most shell executions stored, in start order.
pub const SHELL_ROWS_MAX: usize = 128;
const COMMAND_BYTES: usize = 512;
const CWD_BYTES: usize = 192;
const ID_BYTES: usize = 128;
const CONFLICT_BYTES: usize = 256;
/// The report bytes one answer aims at; an answer shrinks it to fit.
pub const PAGE_BYTES: usize = 4096;
/// The most bytes of the JSON one answer holds.
pub const RESPONSE_MAX_BYTES: usize = 12 * 1024;
/// The most shell executions one answer holds.
pub const SHELL_PAGE_ROWS: usize = 8;

/// One replay's record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayEvidence {
    pub schema: u32,
    pub label: String,
    pub index: u32,
    pub replay_status: Status,
    pub final_report: FinalReport,
    pub shell: ShellSection,
}

/// The root run's final report, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FinalReport {
    /// The replay never started a root run.
    NotStarted,
    /// The replay ended before the root run completed.
    NotCompleted,
    /// The replay completed but the root run left no non-empty report.
    NoFinalOutput,
    /// A report existed but protection could not make any of it safe to show.
    Withheld { source: FinalSource },
    Available {
        source: FinalSource,
        /// Bytes of the protected report before the storage limit.
        total_bytes: usize,
        /// Bytes of it stored: a prefix, cut at a character boundary.
        stored_bytes: usize,
        /// The end of the report was cut off to fit the storage limit.
        truncated: bool,
        text: String,
    },
}

/// Whether the shell executions could be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellState {
    Available,
    /// The replay left no readable event record.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellSection {
    pub state: ShellState,
    pub detail: Option<String>,
    /// Shell starts in the whole record.
    pub total_starts: usize,
    /// Calls that named a job with no recorded start, and `wait` results that
    /// did.
    pub unmatched_controls: u32,
    pub unmatched_waits: u32,
    /// Starts left out of `rows` to fit the file's limits.
    pub omitted: usize,
    pub rows: Vec<ShellRow>,
}

/// One shell start as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellRow {
    pub run_id: Option<String>,
    pub start_call_id: String,
    /// Whether the model made the call itself, not inside another tool.
    pub direct: bool,
    pub parent_call_id: Option<String>,
    /// The full command, or its start when `command_truncated`.
    pub command: Option<String>,
    pub command_truncated: bool,
    pub cwd: Option<String>,
    pub job_id: Option<String>,
    pub poll_count: u32,
    pub other_control_count: u32,
    pub terminal_via: Option<TerminalVia>,
    pub status: ExecutionStatus,
    pub exit_code: Option<i32>,
    pub conflict: Option<String>,
}

fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn bounded(text: &str, max: usize) -> String {
    cut(&safe::text(text), max).to_owned()
}

impl ShellRow {
    fn of(execution: &Execution) -> Self {
        let command = execution.command.as_deref().map(safe::text);
        let command_truncated = command
            .as_ref()
            .is_some_and(|text| text.len() > COMMAND_BYTES);
        Self {
            run_id: execution.run_id.as_deref().map(|id| bounded(id, ID_BYTES)),
            start_call_id: bounded(&execution.start_call_id, ID_BYTES),
            direct: execution.parent_call_id.is_none(),
            parent_call_id: execution
                .parent_call_id
                .as_deref()
                .map(|id| bounded(id, ID_BYTES)),
            command: command.map(|text| cut(&text, COMMAND_BYTES).to_owned()),
            command_truncated,
            cwd: execution.cwd.as_deref().map(|cwd| bounded(cwd, CWD_BYTES)),
            job_id: execution.job_id.as_deref().map(|id| bounded(id, ID_BYTES)),
            poll_count: execution.poll_count,
            other_control_count: execution.other_control_count,
            terminal_via: execution.terminal_via,
            status: execution.status,
            exit_code: execution.exit_code,
            conflict: execution
                .conflict
                .as_deref()
                .map(|note| bounded(note, CONFLICT_BYTES)),
        }
    }
}

fn final_report(output: &FinalOutput) -> FinalReport {
    match output {
        FinalOutput::NotStarted => FinalReport::NotStarted,
        FinalOutput::NotCompleted => FinalReport::NotCompleted,
        FinalOutput::NoFinalOutput => FinalReport::NoFinalOutput,
        FinalOutput::Available { source, text } => match safe::text_checked(text) {
            None => FinalReport::Withheld { source: *source },
            Some(protected) => {
                let stored = cut(&protected, FINAL_STORE_BYTES);
                FinalReport::Available {
                    source: *source,
                    total_bytes: protected.len(),
                    stored_bytes: stored.len(),
                    truncated: stored.len() < protected.len(),
                    text: stored.to_owned(),
                }
            }
        },
    }
}

impl ReplayEvidence {
    /// The record of one replay: `events` are its database's events in order,
    /// or `None` when it left none to read.
    #[must_use]
    pub fn build(
        label: &str,
        index: u32,
        replay_status: Status,
        output: &FinalOutput,
        events: Option<&[Event]>,
    ) -> Self {
        let shell = match events {
            None => ShellSection {
                state: ShellState::Unavailable,
                detail: Some("the replay left no readable event record".into()),
                total_starts: 0,
                unmatched_controls: 0,
                unmatched_waits: 0,
                omitted: 0,
                rows: Vec::new(),
            },
            Some(events) => {
                let evidence = shell_evidence::collect(events);
                let rows: Vec<ShellRow> = evidence
                    .executions
                    .iter()
                    .take(SHELL_ROWS_MAX)
                    .map(ShellRow::of)
                    .collect();
                ShellSection {
                    state: ShellState::Available,
                    detail: None,
                    total_starts: evidence.executions.len(),
                    unmatched_controls: evidence.unmatched_controls,
                    unmatched_waits: evidence.unmatched_waits,
                    omitted: evidence.executions.len() - rows.len(),
                    rows,
                }
            }
        };
        Self {
            schema: SCHEMA,
            label: label.to_owned(),
            index,
            replay_status,
            final_report: final_report(output),
            shell,
        }
    }

    /// The serialized file, with shell rows dropped from the end until it fits
    /// [`FILE_MAX_BYTES`]. The report keeps its own storage limit.
    ///
    /// # Errors
    /// The record cannot be serialized or does not fit even without shell rows.
    pub fn to_bytes(&mut self) -> Result<Vec<u8>, String> {
        loop {
            let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
            if bytes.len() <= FILE_MAX_BYTES {
                return Ok(bytes);
            }
            if self.shell.rows.pop().is_none() {
                return Err(format!(
                    "the record takes {} bytes, over the {FILE_MAX_BYTES} byte limit",
                    bytes.len()
                ));
            }
            self.shell.omitted += 1;
        }
    }

    /// Write the record into `run_dir`, replacing any earlier one.
    ///
    /// # Errors
    /// Why it could not be written.
    pub fn write(&mut self, run_dir: &std::path::Path) -> Result<(), String> {
        let bytes = self.to_bytes()?;
        PinnedDir::open_root(run_dir)
            .and_then(|dir| dir.write(FILE, &bytes))
            .map_err(|error| format!("{}: {error}", run_dir.join(FILE).display()))
    }
}

/// What reading a run's record found.
#[derive(Debug)]
pub enum Loaded {
    Present(Box<ReplayEvidence>),
    /// There is no such file, or it is a link or not a regular file.
    Missing,
    Problem {
        kind: &'static str,
        detail: String,
    },
}

/// Read the record in `run_dir`: never through a link, within
/// [`FILE_MAX_BYTES`], and only a schema this build understands.
#[must_use]
pub fn load(run_dir: &PinnedDir) -> Loaded {
    let problem = |kind, detail: String| Loaded::Problem { kind, detail };
    let file = match run_dir.open_regular(FILE) {
        Ok(Some(file)) => file,
        Ok(None) => return Loaded::Missing,
        Err(error) => return problem("io", error.to_string()),
    };
    let mut bytes = Vec::new();
    match file.take(FILE_MAX_BYTES as u64 + 1).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() > FILE_MAX_BYTES => {
            return problem("too_large", format!("more than {FILE_MAX_BYTES} bytes"));
        }
        Ok(_) => {}
        Err(error) => return problem("io", error.to_string()),
    }
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => return problem("malformed", error.to_string()),
    };
    if value.get("schema").and_then(Value::as_u64) != Some(u64::from(SCHEMA)) {
        return problem(
            "unsupported_schema",
            format!("this build reads schema {SCHEMA}"),
        );
    }
    match serde_json::from_value(value) {
        Ok(evidence) => Loaded::Present(Box::new(evidence)),
        Err(error) => problem("malformed", error.to_string()),
    }
}

/// Which part of a record a reader asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// The start of the report and the start of the shell table.
    Overview,
    /// The report from this byte of the stored text.
    Report(usize),
    /// The shell table from this execution.
    Shell(usize),
}

/// The JSON `value` as it will be shown, and whether it fits the answer limit.
fn shown_len(value: &Value) -> usize {
    safe::json(value).len()
}

/// What the answer says about where the run is, counted in its size.
#[derive(Debug, Clone, Copy, Default)]
pub struct Frame<'a> {
    pub dir: &'a str,
    pub state: &'a str,
}

/// One answer for `part` of `evidence`, never over [`RESPONSE_MAX_BYTES`] once
/// protected.
///
/// # Errors
/// An offset outside what is stored, or in the middle of a character.
pub fn answer(evidence: &ReplayEvidence, part: Part, frame: &Frame<'_>) -> Result<Value, String> {
    let head = |sections: Value| {
        let mut value = json!({
            "run": format!("{}-{}", evidence.label, evidence.index),
            "replay_status": evidence.replay_status,
            "dir": frame.dir,
            "state": frame.state,
        });
        if let (Some(target), Some(extra)) = (value.as_object_mut(), sections.as_object()) {
            target.extend(extra.iter().map(|(key, item)| (key.clone(), item.clone())));
        }
        value
    };
    match part {
        Part::Overview => overview(evidence, &head),
        Part::Report(offset) => {
            let report = report_page(&evidence.final_report, offset, PAGE_BYTES)?;
            let value = head(json!({"final_report": report}));
            fit_report(evidence, offset, value, &head)
        }
        Part::Shell(offset) => shell_answer(evidence, offset, &head),
    }
}

fn overview(evidence: &ReplayEvidence, head: &dyn Fn(Value) -> Value) -> Result<Value, String> {
    let mut bytes = PAGE_BYTES;
    loop {
        let report = report_page(&evidence.final_report, 0, bytes)?;
        let mut rows = SHELL_PAGE_ROWS.min(evidence.shell.rows.len());
        loop {
            let value = head(json!({
                "final_report": report,
                "shell": shell_page(&evidence.shell, 0, rows),
            }));
            if shown_len(&value) <= RESPONSE_MAX_BYTES {
                return Ok(value);
            }
            if rows == 0 {
                break;
            }
            rows -= 1;
        }
        if bytes <= 1 {
            return Ok(head(json!({"final_report": report})));
        }
        bytes = shrink(bytes, 0);
    }
}

fn shrink(bytes: usize, overflow: usize) -> usize {
    bytes
        .saturating_sub((overflow / 2).max(64))
        .clamp(1, bytes - 1)
}

fn fit_report(
    evidence: &ReplayEvidence,
    offset: usize,
    first: Value,
    head: &dyn Fn(Value) -> Value,
) -> Result<Value, String> {
    let mut value = first;
    let mut bytes = PAGE_BYTES;
    while shown_len(&value) > RESPONSE_MAX_BYTES && bytes > 1 {
        let overflow = shown_len(&value) - RESPONSE_MAX_BYTES;
        bytes = shrink(bytes, overflow);
        let report = report_page(&evidence.final_report, offset, bytes)?;
        value = head(json!({"final_report": report}));
    }
    Ok(value)
}

fn shell_answer(
    evidence: &ReplayEvidence,
    offset: usize,
    head: &dyn Fn(Value) -> Value,
) -> Result<Value, String> {
    if offset > evidence.shell.rows.len() {
        return Err(format!(
            "shell_offset {offset} is past the {} stored executions",
            evidence.shell.rows.len()
        ));
    }
    let mut rows = SHELL_PAGE_ROWS.min(evidence.shell.rows.len() - offset);
    loop {
        let value = head(json!({"shell": shell_page(&evidence.shell, offset, rows)}));
        if rows <= 1 || shown_len(&value) <= RESPONSE_MAX_BYTES {
            return Ok(value);
        }
        rows -= 1;
    }
}

/// The report page at `offset` of about `bytes` stored bytes.
fn report_page(report: &FinalReport, offset: usize, bytes: usize) -> Result<Value, String> {
    let (source, total, stored, truncated, text) = match report {
        FinalReport::NotStarted => {
            return Ok(state_only(
                "not_started",
                "the replay never started a root run",
            ));
        }
        FinalReport::NotCompleted => {
            return Ok(state_only(
                "not_completed",
                "the replay ended before the root run completed, so no report is final",
            ));
        }
        FinalReport::NoFinalOutput => {
            return Ok(state_only(
                "no_final_output",
                "the replay completed but the root run left no non-empty report",
            ));
        }
        FinalReport::Withheld { source } => {
            return Ok(json!({
                "state": "withheld",
                "source": source,
                "note": "a report existed but protection could not make any of it safe to show",
            }));
        }
        FinalReport::Available {
            source,
            total_bytes,
            stored_bytes,
            truncated,
            text,
        } => (source, total_bytes, stored_bytes, truncated, text),
    };
    if offset > *stored || text.len() != *stored {
        return Err(format!(
            "report_offset {offset} is outside the {stored} stored bytes of the report"
        ));
    }
    if !text.is_char_boundary(offset) {
        return Err(format!(
            "report_offset {offset} is inside a character; use an offset a previous answer returned"
        ));
    }
    // Reading checks the stored text against the protection in force now: a
    // changed text would move every offset, so it is not shown at all.
    if safe::text_checked(text).as_deref() != Some(text.as_str()) {
        return Ok(json!({
            "state": "withheld_on_read",
            "source": source,
            "total_bytes": total,
            "stored_bytes": stored,
            "truncated": truncated,
            "note": "the stored report no longer passes the current protection unchanged, so its offsets cannot be kept; it is not shown",
        }));
    }
    let mut end = (offset + bytes).min(*stored);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == offset && offset < *stored {
        end = offset + text[offset..].chars().next().map_or(0, char::len_utf8);
    }
    let page = &text[offset..end];
    let (shown, page_protected) = match safe::text_checked(page) {
        Some(shown) => (shown.clone(), shown != page),
        None => (String::new(), true),
    };
    let mut value = json!({
        "state": "available",
        "source": source,
        "total_bytes": total,
        "stored_bytes": stored,
        "truncated": truncated,
        "offset": offset,
        "returned_bytes": end - offset,
        "text": shown,
        "next_report_offset": (end < *stored).then_some(end),
    });
    if page_protected {
        value["page_note"] = Value::String(
            "this page was protected on its own because a cut inside the report exposed a credential-like text; the offsets still count stored bytes".into(),
        );
    }
    Ok(value)
}

fn state_only(state: &str, note: &str) -> Value {
    json!({"state": state, "note": note})
}

fn shell_page(shell: &ShellSection, offset: usize, rows: usize) -> Value {
    let end = (offset + rows).min(shell.rows.len());
    let page = &shell.rows[offset.min(end)..end];
    let mut value = json!({
        "state": shell.state,
        "total_starts": shell.total_starts,
        "stored": shell.rows.len(),
        "omitted": shell.omitted,
        "unmatched_controls": shell.unmatched_controls,
        "unmatched_waits": shell.unmatched_waits,
        "offset": offset,
        "returned": page.len(),
        "next_shell_offset": (end < shell.rows.len()).then_some(end),
        "executions": page,
        "note": "one row per shell start; poll_count counts the poll calls about it and does not add runs. terminal_unobserved means this record holds no end for the start, not that it still runs; only status completed with exit_code 0 is a success",
    });
    if let Some(detail) = &shell.detail {
        value["detail"] = Value::String(detail.clone());
    }
    value
}

#[cfg(test)]
mod tests;
