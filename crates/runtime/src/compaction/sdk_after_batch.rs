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
//!
//! The checkpoint and the column together are within the one summary limit: the checkpoint body
//! is built with the column's share held back ([`reserve`]), and the column is drawn in what the
//! checkpoint left of the limit (`AfterBatch::room`). A batch that is complete when the
//! checkpoint is committed is drawn then, so the window check at the commit counts the column
//! and not the raw batch; one that is not is drawn when it completes, and checked again.

use super::CompactionError;
use super::sdk_result_correspondence::correspondence_values;
use super::sdk_result_section::{ResultSectionError, match_batch, render_result_section};
use crate::agent_loop::LoopState;
use crate::tool_input_secret::{Boundary, check_messages};
use providers::Message;

/// The share of the summary limit that is kept for the column when the batch's results are not
/// all there yet (so their rows cannot be measured): a quarter of the limit.
const UNMEASURED_RESERVE_DIVISOR: usize = 4;

/// What a column of the batch at `first` is drawn as: the last raw result message it stands for
/// and its text.
pub(crate) struct Column {
    pub(crate) last: usize,
    pub(crate) text: String,
}

fn heading(first: usize, last: usize) -> String {
    format!("[RESULTS AFTER THE CHECKPOINT: message_index {first}..={last}]\n")
}

fn drawing_failed(checkpoint: &str, detail: &str) -> CompactionError {
    CompactionError::PrepareFailed(format!(
        "the results of the tool batch that completed after checkpoint {checkpoint} cannot be drawn: {detail}"
    ))
}

/// What a checkpoint holds back from the one summary limit for the column of the batch it is
/// committed over (`wanted`), and the least it may be pushed down to (`required`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Reserve {
    pub(super) wanted: usize,
    pub(super) required: usize,
}

/// The column's reserve for the batch at `first`.
///
/// When every result is there, the column can be measured: `required` is its heading and required
/// rows, `wanted` is the whole column up to a quarter of the limit and never less than `required`.
/// The checkpoint is built with `wanted` held back and, only if its own required part then does not
/// fit, once more with `required`; so a checkpoint and a column whose required parts fit the one
/// limit together are never refused for a share they did not need.
///
/// When a result is still missing the column cannot be measured, and a quarter of the limit is held
/// back with nothing to give up (`wanted == required`). That is a policy, not a measurement: a
/// checkpoint that cannot be made with it is refused before anything is committed, and the run goes
/// on from its old point; giving the share up would move the failure to the draw, where the run
/// stops.
pub(super) fn reserve(
    messages: &[Message],
    first: usize,
    limit: usize,
    checkpoint_id: &str,
    candidate_route: bool,
) -> Result<Reserve, CompactionError> {
    let share = limit / UNMEASURED_RESERVE_DIVISOR;
    let matched = match match_batch(messages, first) {
        Ok(matched) => matched,
        Err(ResultSectionError::MissingResult(_)) => {
            return Ok(Reserve {
                wanted: share,
                required: share,
            });
        }
        Err(other) => return Err(drawing_failed(checkpoint_id, &other.to_string())),
    };
    let last = matched
        .iter()
        .map(|found| found.message)
        .max()
        .unwrap_or(first);
    let values = correspondence_values(messages, first, candidate_route)
        .map_err(|error| drawing_failed(checkpoint_id, &error.to_string()))?;
    let heading = heading(first, last).len();
    let measured = |budget: usize| match render_result_section(messages, first, &values, budget) {
        Ok(section) => Ok(section.text.len()),
        Err(ResultSectionError::RequiredOverflow { required, .. }) => Ok(required),
        Err(other) => Err(drawing_failed(checkpoint_id, &other.to_string())),
    };
    let required = heading.saturating_add(measured(0)?);
    let whole = heading.saturating_add(measured(usize::MAX / 4)?);
    Ok(Reserve {
        wanted: required.max(whole.min(share)),
        required,
    })
}

/// Draws the column of the batch at `first` within `room` bytes, once every call of it has its
/// result: `Ok(None)` while a call still has none. A batch that contradicts its results, a
/// secret in it and a column that does not fit `room` are errors.
pub(crate) fn draw_column(
    messages: &[Message],
    first: usize,
    room: usize,
    checkpoint_id: &str,
    candidate_route: bool,
) -> Result<Option<Column>, CompactionError> {
    let matched = match match_batch(messages, first) {
        Ok(matched) => matched,
        Err(ResultSectionError::MissingResult(_)) => return Ok(None),
        Err(other) => return Err(drawing_failed(checkpoint_id, &other.to_string())),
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
    let heading = heading(first, last);
    let section_room = room.checked_sub(heading.len()).ok_or_else(|| {
        drawing_failed(
            checkpoint_id,
            &format!(
                "the heading needs {} bytes but the column has {room}",
                heading.len()
            ),
        )
    })?;
    let values = correspondence_values(messages, first, candidate_route)
        .map_err(|error| drawing_failed(checkpoint_id, &error.to_string()))?;
    let section = render_result_section(messages, first, &values, section_room)
        .map_err(|error| drawing_failed(checkpoint_id, &error.to_string()))?;
    Ok(Some(Column {
        last,
        text: format!("{heading}{}", section.text),
    }))
}

/// Draws the batch the latest checkpoint was committed over, once it is complete. `Ok(true)`
/// when the column was drawn and recorded now; `Ok(false)` when there is nothing to draw (no
/// undrawn batch, or a call of the batch still has no result). The column takes the room the
/// checkpoint left it (typed data), so the two together are within the summary limit. A batch
/// that contradicts its results, a secret in it, a column that cannot be drawn in that room and
/// a projection that does not fit the window are errors, and nothing is recorded for them.
pub(crate) fn draw_after_batch(state: &mut LoopState) -> Result<bool, CompactionError> {
    let Some((checkpoint, first, room)) = state.context.undrawn_after_batch() else {
        return Ok(false);
    };
    let checkpoint_id = checkpoint.id.clone();
    let Some(column) = draw_column(
        &state.context.messages,
        first,
        room,
        &checkpoint_id,
        state.candidate_route(),
    )?
    else {
        return Ok(false);
    };
    let (last, text) = (column.last, column.text);

    // The whole projection, not the column alone, has to fit the window B is sent in.
    let mut drawn = state.context.clone();
    if !drawn.record_drawn_batch(last, text) {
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
