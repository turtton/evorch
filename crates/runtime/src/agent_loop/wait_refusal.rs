//! A `wait` is refused, not parked, when an earlier call of its own batch that should have
//! reached a lead or peer returned an error: the model has not read that error yet. Judged from
//! the raw history alone, so a live wait and one restored after a restart get the same answer
//! and no record is added.
use providers::{ContentBlock, Message, Role};

/// Calls whose error means a report, message or answer did not reach the lead or peer.
fn delivery_call(name: &str) -> bool {
    matches!(
        name,
        "lane_report" | "send" | "send_message" | "answer_subagent_question"
    )
}

/// The first delivery call before the `wait` being decided, in the current batch, whose result
/// is an error: `(tool name, call id)`. The batch is the last assistant message. Its calls are
/// paired with the results that follow it in recorded order (results are recorded in call
/// order), and each pair must carry the same ID; the first call without a result must be the
/// `wait` named `wait_id`. IDs are not assumed unique (an empty or repeated ID is matched by
/// position). Any mismatch means no refusal.
pub(super) fn failed_delivery_before(
    messages: &[Message],
    wait_id: &str,
) -> Option<(String, String)> {
    let batch = messages
        .iter()
        .rposition(|message| message.role == Role::Assistant)?;
    let mut results = messages[batch + 1..]
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error,
                ..
            } => Some((tool_call_id.as_str(), *is_error)),
            _ => None,
        });
    let mut failed = None;
    for block in &messages[batch].content {
        let ContentBlock::ToolUse { id, name, .. } = block else {
            continue;
        };
        match results.next() {
            Some((result_id, is_error)) => {
                if result_id != id.as_str() {
                    return None;
                }
                if is_error && failed.is_none() && delivery_call(name) {
                    failed = Some((name.clone(), id.clone()));
                }
            }
            // The first call without a result is the one being decided.
            None => {
                return if name == "wait" && id == wait_id {
                    failed
                } else {
                    None
                };
            }
        }
    }
    None
}

pub(super) fn refusal(call: &str, id: &str) -> String {
    format!(
        "Not waiting: {call} call {id} failed earlier in this tool batch, so its error has not reached you yet. Read that error, call {call} again with a correction if it is still needed, then call wait in a later turn."
    )
}
