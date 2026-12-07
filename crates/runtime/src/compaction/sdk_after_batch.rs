//! The batch that completes after an SDK checkpoint and before the request that starts from it
//! (B), drawn by the host (1B-b2 6b-T2, A6).
//!
//! A run whose SDK session waits on a tool batch is compacted with a cut that ends before that
//! batch (`compaction::compact_candidate`); the checkpoint's typed data names the batch. The
//! session that takes the run over is given user input only, so the batch is not sent to it as
//! messages: once every call of the batch has its result, the host checks the batch with the
//! closed list of the results column, draws one column with the same rules and budget, and the
//! visible projection puts that column where the raw batch is (`AgentContext::visible_messages`).
//! The provider draws nothing. The raw batch stays in the canonical history, and what is drawn
//! is a pure function of it, so a run that is restarted before B is sent builds the same B.
//!
//! The projection as a whole (system, tools, the checkpoint and the column) is checked against
//! the window before anything is recorded.

use super::CompactionError;
use super::sdk_result_correspondence::correspondence_values;
use super::sdk_result_section::{ResultSectionError, match_batch, render_result_section};
use crate::agent_loop::LoopState;
use crate::tool_input_secret::{Boundary, check_messages};

/// Draws the batch the latest checkpoint was committed over, once it is complete. `Ok(true)`
/// when the column was drawn and recorded now; `Ok(false)` when there is nothing to draw (no
/// undrawn batch, or a call of the batch still has no result). A batch that contradicts its
/// results, a secret in it, a column that cannot be drawn within the summary limit and a
/// projection that does not fit the window are errors, and nothing is recorded for them.
pub(crate) fn draw_after_batch(state: &mut LoopState) -> Result<bool, CompactionError> {
    let Some((checkpoint, first)) = state.context.undrawn_after_batch() else {
        return Ok(false);
    };
    let checkpoint_id = checkpoint.id.clone();
    let messages = &state.context.messages;
    let matched = match match_batch(messages, first) {
        Ok(matched) => matched,
        Err(ResultSectionError::MissingResult(_)) => return Ok(false),
        Err(other) => return Err(drawing_failed(&checkpoint_id, &other.to_string())),
    };
    let last = matched
        .iter()
        .map(|found| found.message)
        .max()
        .unwrap_or(first);
    check_messages(
        (first..=last).map(|index| (index, &messages[index])),
        Boundary::Compaction,
    )?;
    let heading = format!("[RESULTS AFTER THE CHECKPOINT: message_index {first}..={last}]\n");
    let limit = usize::try_from(state.shared.compaction.max_summary_bytes).unwrap_or(usize::MAX);
    let room = limit.checked_sub(heading.len()).ok_or_else(|| {
        drawing_failed(
            &checkpoint_id,
            &format!(
                "the heading needs {} bytes but the limit is {limit}",
                heading.len()
            ),
        )
    })?;
    let values = correspondence_values(messages, first)
        .map_err(|error| drawing_failed(&checkpoint_id, &error.to_string()))?;
    let section = render_result_section(messages, first, &values, room)
        .map_err(|error| drawing_failed(&checkpoint_id, &error.to_string()))?;
    let text = format!("{heading}{}", section.text);

    // The whole projection, not the column alone, has to fit the window B is sent in.
    let mut drawn = state.context.clone();
    if !drawn.record_drawn_batch(last, text.clone()) {
        return Err(drawing_failed(
            &checkpoint_id,
            "the checkpoint holds no undrawn batch",
        ));
    }
    let visible = drawn.visible_messages();
    let estimated = state.estimated_context_tokens(&visible);
    let (window, _) = state.resolved_context_window();
    if estimated >= window {
        return Err(CompactionError::PrepareFailed(format!(
            "the results of the tool batch at message {first} that completed after checkpoint {checkpoint_id} do not fit the context window with it: about {estimated} tokens of {window}"
        )));
    }
    state.context = drawn;
    Ok(true)
}

fn drawing_failed(checkpoint: &str, detail: &str) -> CompactionError {
    CompactionError::PrepareFailed(format!(
        "the results of the tool batch that completed after checkpoint {checkpoint} cannot be drawn: {detail}"
    ))
}
