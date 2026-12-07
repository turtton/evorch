//! The summary of an idle compaction.
//!
//! The ordinary summary sends a different system prompt and no tools, so the prompt
//! cache of the conversation cannot serve it. An idle compaction exists to spend the
//! last seconds of a still-warm cache, so its request is the conversation's last
//! successful request, byte for byte, followed by the final answer and one
//! instruction naming what to summarize.
use event_bus::CompactionMode;
use providers::{ContentBlock, FinishReason, Message, Role, Usage};

use super::cut::{BoundaryMode, select_cut};
use super::estimator::{estimate_tokens, estimated_usage};
use super::progress::Operation;
use super::summary::{SummarizeError, drive_summary_stream, summary_text};
use crate::agent_loop::LoopState;
use crate::btw::BtwSnapshot;
use crate::context::AgentContext;
use crate::error::RuntimeError;

const EXCERPT_CHARS: usize = 160;

/// Whether every checkpoint of `context` is an ordinary text summary.
///
/// A checkpoint that protects history, or whose body is an opaque provider blob, has no
/// readable correspondence between what was sent, what can be summarized and what the
/// new range replaces, so such a conversation is not idle-compacted.
pub(crate) fn checkpoints_are_ordinary_text(context: &AgentContext) -> bool {
    context.checkpoints().iter().all(|checkpoint| {
        !checkpoint.protects_history
            && checkpoint
                .summary
                .content
                .iter()
                .all(|block| matches!(block, ContentBlock::Text { .. }))
    })
}

/// Whether every checkpoint of `context` carries the typed data of the SDK projection, which is
/// all the host's own summary of an SDK run reads of an earlier one.
pub(crate) fn sdk_checkpoints_are_readable(context: &AgentContext) -> bool {
    context
        .checkpoints()
        .iter()
        .all(|checkpoint| checkpoint.sdk_projection.is_some())
}

/// Whether the visible history has a safe range to replace.
pub(crate) fn has_safe_cut(context: &AgentContext, keep_recent_tokens: u64) -> bool {
    let visible = context.visible_messages();
    let protected_prefix = usize::from(
        visible
            .first()
            .is_some_and(|message| message.role == Role::System),
    );
    select_cut(
        &visible,
        keep_recent_tokens,
        protected_prefix,
        BoundaryMode::UserOnly,
        0,
    )
    .is_some()
}

fn first_text(message: &Message) -> &str {
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or("")
}

fn is_user_text(message: &Message) -> bool {
    message.role == Role::User && matches!(message.content.first(), Some(ContentBlock::Text { .. }))
}

/// The instruction that follows the frozen history: which part to summarize, named by
/// the first message that stays (its position among user messages and its opening text).
pub(crate) fn instruction(visible: &[Message], retained: usize) -> String {
    let ordinal = visible[..=retained]
        .iter()
        .filter(|message| is_user_text(message))
        .count();
    let excerpt: String = first_text(&visible[retained])
        .chars()
        .take(EXCERPT_CHARS)
        .map(|character| if character == '\n' { ' ' } else { character })
        .collect();
    format!(
        "This is a one-off request to write a continuation checkpoint for the conversation \
above. It is not part of the conversation.\n\n\
Summarize only the part of the conversation that comes before user message number {ordinal} \
(the one that begins with: \"{excerpt}\"). That message and everything after it stay in the \
conversation word for word, so do not repeat them. If the conversation already contains a \
[COMPACTION CHECKPOINT ...] summary, carry its contents forward.\n\n\
Preserve the original goal and contract, unfinished tasks, key decisions, changed files, \
verification results, unresolved items, recent context, and every agent message. Keep exact \
file paths, test result lines, unresolved markers and agent-message identifiers. Use terse \
markdown bullets. Do not call any tools."
    )
}

/// Sends the idle summary request and returns the summary text.
///
/// Tool calls, abnormal finishes and empty text are failures: the answer is never
/// executed and never falls back to a different model.
pub(crate) async fn summarize(
    state: &LoopState,
    snapshot: &BtwSnapshot,
    instruction: String,
    operation: &mut Operation,
) -> (Result<String, SummarizeError>, Option<Usage>) {
    let Some(request) = snapshot.idle_summary_request(instruction) else {
        return (
            Err(SummarizeError::Model(RuntimeError::Model {
                reason: "the conversation's last request has not settled".into(),
            })),
            None,
        );
    };
    let request_tokens =
        estimate_tokens(&request.messages).saturating_add(state.estimated_tool_tokens());
    let settings = &state.shared.compaction;
    let mut progress = operation.path(CompactionMode::ModelSummary);
    let bus = event_bus::EventBus::new(32);
    let completion = async {
        snapshot
            .send_idle_summary(&request, &bus)
            .await
            .map_err(|reason| RuntimeError::Model { reason })
    };
    let response = drive_summary_stream(
        &bus,
        completion,
        std::time::Duration::from_secs(settings.summary_idle_timeout_secs),
        std::time::Duration::from_secs(settings.summary_timeout_secs),
        &mut Some(&mut progress),
    )
    .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => return (Err(error), None),
    };
    let usage = if response.usage_reported {
        response.usage
    } else {
        estimated_usage(request_tokens, &response.message)
    };
    let called_tool = response.finish_reason == FinishReason::ToolUse
        || response
            .message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
    if called_tool {
        return (
            Err(SummarizeError::AbnormalFinish {
                reason: "tool_use".into(),
            }),
            Some(usage),
        );
    }
    (summary_text(&response), Some(usage))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(role: Role, value: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: value.to_string(),
            }],
        }
    }

    // Given: a history whose second user message stays / When: the instruction is built
    // Then: it names that message by number and opening text, on one line
    #[test]
    fn instruction_names_the_first_retained_user_message() {
        let visible = [
            text(Role::System, "system"),
            text(Role::User, "goal"),
            text(Role::Assistant, "answer"),
            text(Role::User, "second\nline of the retained message"),
            text(Role::Assistant, "reply"),
        ];

        let instruction = instruction(&visible, 3);

        assert!(
            instruction.contains("user message number 2"),
            "{instruction}"
        );
        assert!(
            instruction.contains("begins with: \"second line of the retained message\""),
            "{instruction}"
        );
        assert!(instruction.contains("Do not call any tools."));
    }

    // Given: a long retained message / When: the instruction is built
    // Then: only its opening is quoted, on a character boundary
    #[test]
    fn instruction_quotes_a_bounded_excerpt() {
        let long = "あ".repeat(500);
        let visible = [text(Role::User, "goal"), text(Role::User, &long)];

        let instruction = instruction(&visible, 1);

        assert!(instruction.contains(&"あ".repeat(EXCERPT_CHARS)));
        assert!(!instruction.contains(&"あ".repeat(EXCERPT_CHARS + 1)));
    }
}
