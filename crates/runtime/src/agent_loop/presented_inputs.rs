//! The transcript's display copy of input the run's user did not type
//! ([`MessageEvent::InputPresented`]). A site publishes it after the text is in the run's context,
//! and after the durable commit where it has one. Nothing in the runtime reads it back.

use event_bus::{
    AgentMessageKind, AnswerOrigin, Event, MessageEvent, PresentedInput, PresentedInputKind,
    UserQuestion,
};

use super::LoopState;
use crate::mailbox::QueuedMessage;

/// The longest summary line a writer sends.
const SUMMARY_MAX_BYTES: usize = 200;

impl LoopState {
    /// Publishes the display copy of `text`, which the context holds by now.
    pub(crate) fn present_input(&self, source: PresentedInput, text: &str) {
        self.shared
            .bus
            .emit(Event::new(MessageEvent::InputPresented {
                run_id: self.task.run_id.to_string(),
                source,
                text: text.to_owned(),
            }));
    }
}

/// A source that carries nothing but its kind.
pub(crate) fn source(kind: PresentedInputKind) -> PresentedInput {
    PresentedInput {
        kind,
        topic: None,
        summary: None,
        sender_run_id: None,
        sender_thread_id: None,
        lane_id: None,
        item_id: None,
        truncated_from_bytes: None,
    }
}

/// The first non-empty line of `text`, cut to the length of a summary.
pub(crate) fn summary_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(line[..line.floor_char_boundary(SUMMARY_MAX_BYTES)].to_owned())
}

/// The source of a message taken from the run's mailbox.
pub(super) fn message_source(queued: &QueuedMessage) -> PresentedInput {
    let message = &queued.message;
    // The notice's own text opens with its header, so the summary is built here.
    if let Some(notice) = queued.question_notice() {
        let summary = if notice.blocking {
            "question (blocking)"
        } else {
            "question (not blocking)"
        };
        return PresentedInput {
            summary: Some(summary.to_owned()),
            sender_run_id: Some(notice.child.to_string()),
            item_id: Some(notice.id.clone()),
            ..source(PresentedInputKind::QuestionNotice)
        };
    }
    if let Some(notice) = queued.completion_notice() {
        let finished = summary_line(&message.content)
            .map_or_else(|| "finished".to_owned(), |line| format!("finished: {line}"));
        return PresentedInput {
            summary: summary_line(&finished),
            sender_run_id: Some(notice.child.to_string()),
            item_id: Some(message.message_id.clone()),
            ..source(PresentedInputKind::CompletionNotice)
        };
    }
    let kind = match message.kind {
        AgentMessageKind::Send => PresentedInputKind::Send,
        AgentMessageKind::Reply => PresentedInputKind::Reply,
        AgentMessageKind::Steering => PresentedInputKind::Steering,
    };
    PresentedInput {
        summary: summary_line(&message.content),
        sender_run_id: (message.sender_run_id != "runtime").then(|| message.sender_run_id.clone()),
        item_id: Some(message.message_id.clone()),
        ..source(kind)
    }
}

/// The source of an answer another agent gave; none for the user's own answer.
pub(super) fn answer_source(question: &UserQuestion) -> Option<PresentedInput> {
    let (kind, run, thread) = match question.answer_origin.as_ref()? {
        AnswerOrigin::ParentAgent { answered_by_run_id } => {
            (PresentedInputKind::ParentAnswer, answered_by_run_id, None)
        }
        AnswerOrigin::LaneLead { run_id, thread_id } => {
            (PresentedInputKind::LaneAnswer, run_id, Some(thread_id))
        }
        _ => return None,
    };
    Some(PresentedInput {
        summary: question.answer.as_deref().and_then(summary_line),
        sender_run_id: Some(run.clone()),
        sender_thread_id: thread.cloned(),
        item_id: Some(question.id.clone()),
        ..source(kind)
    })
}
