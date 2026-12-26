//! Input the person did not type: one muted line, never a user bubble. The body is not read.
use egui::Ui;
use workbench_protocol::{
    ids::{RunId, ThreadId},
    lane_attention::LaneId,
    views::{AgentInputKind, AgentInputView},
};

use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::FONT_SMALL;

pub(in crate::core_client) fn line(input: &AgentInputView) -> String {
    let kind = match input.kind {
        AgentInputKind::TaskPrompt => "Task",
        AgentInputKind::LaneBrief => "Lane brief",
        AgentInputKind::Handoff => "Hand-off",
        AgentInputKind::Send => "Message",
        AgentInputKind::Reply => "Reply",
        AgentInputKind::Steering => "Steering",
        AgentInputKind::CompletionNotice => "Completion",
        AgentInputKind::QuestionNotice => "Question",
        AgentInputKind::ParentAnswer => "Answer",
        AgentInputKind::LaneAnswer => "Lane answer",
        AgentInputKind::LaneNotification => "Lane notification",
        AgentInputKind::WorkspaceUpdate => "Workspace update",
        AgentInputKind::HarnessNotice => "Harness notice",
        AgentInputKind::Other => "Input",
    };
    let sender = input
        .sender_run
        .as_ref()
        .map(RunId::as_str)
        .or_else(|| input.sender_thread.as_ref().map(ThreadId::as_str))
        .or_else(|| input.lane.as_ref().map(LaneId::as_str));
    let mut line = kind.to_owned();
    if let Some(sender) = sender {
        line.push_str(" from ");
        line.push_str(sender);
    }
    if let Some(summary) = &input.summary {
        line.push_str(": ");
        line.push_str(summary);
    }
    line
}

pub(super) fn row(ui: &mut Ui, input: &AgentInputView) {
    let text = muted(icons::with_icon(icons::INFO, line(input))).size(FONT_SMALL);
    ui.add(egui::Label::new(text).truncate());
}
