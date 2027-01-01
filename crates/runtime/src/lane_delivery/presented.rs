//! The transcript's display copy of each notice a lane batch delivers: what of the batch's text is
//! the notice's own, and the source its row shows.

use crate::agent_loop::presented_inputs::{source, summary_line};
use event_bus::lane::{LaneNotification, LaneNotificationKind};
use event_bus::{LaneReport, PresentedInput, PresentedInputKind};
use serde_json::Value;
use storage::lane_instructions::LaneInstructionRecord;

/// What one notice added to the batch: the lines it owns and the data its summary comes from.
/// Only what the text holds is kept, so a summary never tells more than its row.
#[derive(Default)]
pub(super) struct Shown<'a> {
    pub(super) text: String,
    pub(super) report: Option<&'a LaneReport>,
    pub(super) group: Option<&'a str>,
    pub(super) instruction: Option<LaneInstructionRecord>,
}

/// The source of a notice's row. The notice names its sender by thread, never by run.
pub(super) fn notice_source(notice: &LaneNotification, shown: &Shown<'_>) -> PresentedInput {
    let (topic, summary) = describe(notice, shown);
    PresentedInput {
        topic: Some(topic.to_owned()),
        summary: summary.as_deref().and_then(summary_line),
        sender_thread_id: Some(notice.source_thread_id.clone()),
        lane_id: Some(notice.lane_id.clone()),
        item_id: Some(notice.notification_id.clone()),
        ..source(PresentedInputKind::LaneNotification)
    }
}

/// The topic and summary of a notice, from structured data only.
fn describe(notice: &LaneNotification, shown: &Shown<'_>) -> (&'static str, Option<String>) {
    let report = || match shown.report {
        Some(report) => Some(with_status(report.status.as_str(), &report.summary)),
        None => notice.report_seq.map(|seq| format!("report #{seq}")),
    };
    match &notice.kind {
        LaneNotificationKind::Ready { .. } => ("ready", report()),
        LaneNotificationKind::Failed { .. } => ("failed", report()),
        LaneNotificationKind::Milestone => ("milestone", report()),
        LaneNotificationKind::Question { question_id, .. } => (
            "question",
            Some(
                shown
                    .group
                    .and_then(question_summary)
                    .unwrap_or_else(|| format!("question {question_id}")),
            ),
        ),
        LaneNotificationKind::Instruction { instruction_seq } => {
            let Some(record) = &shown.instruction else {
                return (
                    "instruction",
                    Some(format!("instruction #{instruction_seq}")),
                );
            };
            let topic = record.kind.as_str();
            let summary = instruction_summary(&record.body)
                .unwrap_or_else(|| format!("{topic} #{instruction_seq}"));
            (topic, Some(summary))
        }
        LaneNotificationKind::Handover {
            status, summary, ..
        } => ("handover", Some(with_status(status.as_str(), summary))),
        LaneNotificationKind::InstructionsWithdrawn {
            withdrawn_instructions,
            cause,
            ..
        } => (
            storage::lane_delivery::INSTRUCTIONS_WITHDRAWN,
            Some(format!(
                "{withdrawn_instructions} undelivered instructions withdrawn ({})",
                cause.as_str()
            )),
        ),
        LaneNotificationKind::Answer { question_id, .. } => {
            ("answer", Some(format!("answer {question_id}")))
        }
        LaneNotificationKind::UserAnswered { question_id, .. } => (
            "user_answered",
            Some(format!("user answered {question_id}")),
        ),
        LaneNotificationKind::Closed { close_id } => ("closed", Some(format!("close {close_id}"))),
        LaneNotificationKind::Nudge { episode_id } => {
            ("nudge", Some(format!("nudge {episode_id}")))
        }
        LaneNotificationKind::Intervention { input_id } => {
            ("intervention", Some(format!("intervention {input_id}")))
        }
        _ => ("notification", None),
    }
}

fn with_status(status: &str, summary: &str) -> String {
    summary_line(summary).map_or_else(|| status.to_owned(), |line| format!("{status}: {line}"))
}

/// The count and name of a question group line, in its full or summary form.
fn question_summary(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    let group = value.get("question_group")?;
    let questions = group.get("questions")?.as_array()?;
    let name = group
        .get("title")
        .and_then(Value::as_str)
        .and_then(summary_line)
        .or_else(|| {
            let heading = questions.first()?.get("heading")?.as_str()?;
            summary_line(heading)
        })?;
    let noun = if questions.len() == 1 {
        "question"
    } else {
        "questions"
    };
    Some(format!("{} {noun}: {name}", questions.len()))
}

/// The first line of a supplement's message or of a revised brief's objective.
fn instruction_summary(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    value
        .pointer("/lane_instruction/message")
        .or_else(|| value.pointer("/lane_instruction/brief/objective"))
        .and_then(Value::as_str)
        .and_then(summary_line)
}
