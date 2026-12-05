//! SDK-only host projection of a checkpoint body (1B-b2 H-2). Every boundary builds the
//! body again from the canonical history and from typed data, never from the text of the
//! previous checkpoint, so its size does not grow with the number of boundaries.
//!
//! The projection draws, in this order of budget:
//! 1. the one fixed notice, the headings and the required rows of the results column
//!    ([`super::sdk_result_section`]) with the identifiers its extractor
//!    ([`super::sdk_result_correspondence`]) read from the canonical batch;
//! 2. the bodies of the latest completed batch's results;
//! 3. older progress: short fields with their source, newest first, and one range
//!    reference for everything older that no field keeps.
//!
//! The purpose (the first user message) and the undelivered input stay outside the body,
//! as raw messages or as ordered blocks of the checkpoint message ([`carried_blocks`]).
//!
//! The projection is only switched on by `CompactionLoopState::sdk_projection`, which no
//! product path sets: resolving the destination is the caller's job (S2-A).

use std::collections::HashSet;

use providers::{ContentBlock, Message, Role, ToolResultContent};

use super::sdk_result_correspondence::correspondence_values;
use super::sdk_result_section::{
    QUOTED_RECORD_NOTICE, marker_row, match_batch, quote_encode, render_result_section,
};
use super::summary::is_unfinished_task_line;
use crate::context::{CompactionCheckpoint, ProgressField, ProgressKind, SdkProjection};

/// Bytes kept free for the one range line that folds older progress, so that dropping a
/// field for lack of budget can always be recorded.
const FOLD_RESERVE: usize = 200;
/// Most fields of one kind a checkpoint keeps; older ones fold into the range line.
const MAX_FIELDS_PER_KIND: usize = 8;
/// Bytes of an unreadable-by-type body (a checkpoint without typed data) kept once.
const EARLIER_EXCERPT_BYTES: usize = 2_048;
const HEADER_PREFIX: &str = "[COMPACTION CHECKPOINT ";
const PROGRESS_HEADING: &str = "## 古い経過\n";

/// The body of a checkpoint (without its `[COMPACTION CHECKPOINT …]` line and without the
/// working-note attachment) and the typed data that rebuilds the next one.
pub(super) struct Built {
    pub(super) body: String,
    pub(super) data: SdkProjection,
}

pub(super) struct Inputs<'a> {
    /// The run's canonical history, in raw order.
    pub(super) messages: &'a [Message],
    /// The raw range the checkpoint replaces.
    pub(super) range: (usize, usize),
    /// The latest checkpoint when it is a protected projection.
    pub(super) previous: Option<&'a CompactionCheckpoint>,
    /// Bytes the body may take: the summary limit less the checkpoint line and the
    /// attachment, which are counted before anything else.
    pub(super) budget: usize,
}

pub(super) fn build(inputs: &Inputs<'_>) -> Result<Built, String> {
    let (start, end) = inputs.range;
    let messages = inputs.messages;
    if start >= end || end > messages.len() {
        return Err(format!("range {start}..{end} is not inside the history"));
    }
    let stored = inputs
        .previous
        .and_then(|previous| previous.sdk_projection.as_ref());

    let batch = latest_batch(messages, inputs.range)?;
    if let Some(stored_batch) = stored.and_then(|data| data.results_batch)
        && batch
            .as_ref()
            .is_none_or(|(index, _)| *index < stored_batch)
    {
        return Err(format!(
            "the completed batch at message {stored_batch} that the previous checkpoint drew is no longer in the history"
        ));
    }

    let skipped = batch
        .as_ref()
        .map_or(0..0, |(index, last)| *index..*last + 1);
    let mut candidates = carried_fields(inputs.previous, stored);
    candidates.extend(new_fields(messages, inputs, stored, &skipped));
    let (fields, dropped) = select_fields(candidates);
    let mut folded = stored.and_then(|data| data.folded);
    fold(&mut folded, &dropped);

    let has_progress = !fields.is_empty() || folded.is_some();
    let reserve = if has_progress { FOLD_RESERVE } else { 0 };
    let mut body = match &batch {
        Some((index, _)) => {
            let values = correspondence_values(messages, *index).map_err(|e| e.to_string())?;
            let section = render_result_section(
                messages,
                *index,
                &values,
                inputs.budget.saturating_sub(reserve),
            )
            .map_err(|e| e.to_string())?;
            section.text
        }
        None => {
            if inputs.budget < QUOTED_RECORD_NOTICE.len() + 1 {
                return Err(format!(
                    "the notice needs {} bytes but the budget is {}",
                    QUOTED_RECORD_NOTICE.len() + 1,
                    inputs.budget
                ));
            }
            format!("{QUOTED_RECORD_NOTICE}\n")
        }
    };
    if body.len() > inputs.budget {
        return Err(format!(
            "the results column needs {} bytes but the budget is {}",
            body.len(),
            inputs.budget
        ));
    }

    let (rows, kept, dropped_for_space) = fit_progress(&fields, inputs.budget - body.len());
    fold(&mut folded, &dropped_for_space);
    body.push_str(&rows);
    if let Some(range) = folded {
        let row = fold_row(range);
        if body.len() + row.len() > inputs.budget {
            return Err(format!(
                "the range reference needs {} bytes but only {} remain",
                row.len(),
                inputs.budget.saturating_sub(body.len())
            ));
        }
        body.push_str(&row);
    }
    debug_assert!(body.len() <= inputs.budget);
    Ok(Built {
        body,
        data: SdkProjection {
            results_batch: batch.map(|(index, _)| index),
            progress: kept,
            folded,
        },
    })
}

/// The newest completed batch inside `range`: the assistant message's index and the raw
/// index of its last result message. A batch whose results are not all inside the range
/// belongs to the raw tail and is not drawn. A malformed batch fails the projection:
/// nothing is skipped silently.
fn latest_batch(
    messages: &[Message],
    (start, end): (usize, usize),
) -> Result<Option<(usize, usize)>, String> {
    for index in (start..end).rev() {
        let message = &messages[index];
        let has_calls = message.role == Role::Assistant
            && message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
        if !has_calls {
            continue;
        }
        let matched = match_batch(messages, index).map_err(|e| e.to_string())?;
        let last = matched
            .iter()
            .map(|found| found.message)
            .max()
            .unwrap_or(index);
        if last >= end {
            continue;
        }
        return Ok(Some((index, last)));
    }
    Ok(None)
}

/// Fields the previous checkpoint holds: its typed fields, or, for a protected checkpoint
/// without typed data, one bounded excerpt of its own body (the first block; the
/// attachment blocks after it are the host's and are never summary material).
fn carried_fields(
    previous: Option<&CompactionCheckpoint>,
    stored: Option<&SdkProjection>,
) -> Vec<ProgressField> {
    if let Some(data) = stored {
        return data.progress.clone();
    }
    let Some(previous) = previous else {
        return Vec::new();
    };
    let Some(ContentBlock::Text { text }) = previous.summary.content.first() else {
        return Vec::new();
    };
    let body = match text.split_once('\n') {
        Some((first, rest)) if first.starts_with(HEADER_PREFIX) => rest,
        _ => text.as_str(),
    };
    if body.trim().is_empty() {
        return Vec::new();
    }
    let (kept, original) = cut_at_boundary(body, EARLIER_EXCERPT_BYTES);
    vec![ProgressField {
        kind: ProgressKind::Earlier,
        source: previous.range.1.saturating_sub(1),
        text: kept.to_owned(),
        original_bytes: original,
    }]
}

/// Fields of the messages after the previous protected projection, up to the range end,
/// and of the batch the previous results column drew when a newer batch replaces it. The
/// messages of the batch drawn now are left out: the results column shows them.
fn new_fields(
    messages: &[Message],
    inputs: &Inputs<'_>,
    stored: Option<&SdkProjection>,
    skipped: &std::ops::Range<usize>,
) -> Vec<ProgressField> {
    let (start, end) = inputs.range;
    let mut from = inputs
        .previous
        .map_or(start, |previous| previous.range.1.max(start));
    if let Some(drawn) = stored.and_then(|data| data.results_batch) {
        from = from.min(drawn.max(start));
    }
    let mut fields = Vec::new();
    for (index, message) in messages.iter().enumerate().take(end).skip(from) {
        if skipped.contains(&index) {
            continue;
        }
        for block in &message.content {
            match (message.role, block) {
                (Role::Assistant, ContentBlock::Text { text }) => {
                    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
                        if let Some(kind) = classify(line) {
                            fields.push(field(kind, index, line));
                        }
                    }
                }
                (Role::User, ContentBlock::ToolResult { content, .. }) => {
                    for part in content {
                        let ToolResultContent::Text { text } = part else {
                            continue;
                        };
                        for line in text.lines().map(str::trim) {
                            if line.contains("test result:") || line.contains("passed;") {
                                fields.push(field(ProgressKind::Verification, index, line));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    fields
}

fn classify(line: &str) -> Option<ProgressKind> {
    if line.contains("Decision:") || line.contains("決定:") {
        Some(ProgressKind::Decision)
    } else if line.to_ascii_lowercase().contains("unresolved") {
        Some(ProgressKind::Unresolved)
    } else if is_unfinished_task_line(line) {
        Some(ProgressKind::Unfinished)
    } else {
        None
    }
}

fn field(kind: ProgressKind, source: usize, line: &str) -> ProgressField {
    let (kept, original) = cut_at_boundary(line, ProgressField::MAX_TEXT_BYTES);
    ProgressField {
        kind,
        source,
        text: kept.to_owned(),
        original_bytes: original,
    }
}

/// The longest prefix of `text` of at most `max` bytes that ends on a character, and the
/// byte length of `text`.
fn cut_at_boundary(text: &str, max: usize) -> (&str, usize) {
    if text.len() <= max {
        return (text, text.len());
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], text.len())
}

/// Newest source first, one field per (kind, text), at most [`MAX_FIELDS_PER_KIND`] per
/// kind. The fields dropped by those rules are returned so that their sources fold.
fn select_fields(mut candidates: Vec<ProgressField>) -> (Vec<ProgressField>, Vec<ProgressField>) {
    candidates.sort_by(|a, b| b.source.cmp(&a.source).then(a.kind.cmp(&b.kind)));
    let mut seen = HashSet::new();
    let mut counts = std::collections::HashMap::new();
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for candidate in candidates {
        if !seen.insert((candidate.kind, candidate.text.clone())) {
            continue;
        }
        let count = counts.entry(candidate.kind).or_insert(0_usize);
        if *count >= MAX_FIELDS_PER_KIND {
            dropped.push(candidate);
            continue;
        }
        *count += 1;
        kept.push(candidate);
    }
    (kept, dropped)
}

fn kind_label(kind: ProgressKind) -> &'static str {
    match kind {
        ProgressKind::Unfinished => "未完了",
        ProgressKind::Decision => "決定",
        ProgressKind::Unresolved => "未解決",
        ProgressKind::Verification => "検証",
        ProgressKind::Earlier => "旧 checkpoint",
    }
}

/// The rows of one field: a host row with its source, the quoted text, and the actual
/// excerpt marker when the line was cut.
fn field_rows(field: &ProgressField) -> String {
    let mut rows = format!(
        "- {} 出典=message_index:{}\n",
        kind_label(field.kind),
        field.source
    );
    rows.push_str(&quote_encode(&field.text, usize::MAX).0);
    if field.text.len() < field.original_bytes {
        rows.push_str(&marker_row(field.text.len(), field.original_bytes));
    }
    rows
}

/// The rows of the fields that fit `room` (newest first; a field that does not fit is
/// skipped and an older, smaller one may still fit), the fields kept and the ones dropped.
fn fit_progress(
    fields: &[ProgressField],
    room: usize,
) -> (String, Vec<ProgressField>, Vec<ProgressField>) {
    let mut rows = String::new();
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for field in fields {
        let one = field_rows(field);
        let heading = if kept.is_empty() {
            PROGRESS_HEADING.len()
        } else {
            0
        };
        if rows.len() + heading + one.len() > room.saturating_sub(FOLD_RESERVE) {
            dropped.push(field.clone());
            continue;
        }
        if kept.is_empty() {
            rows.push_str(PROGRESS_HEADING);
        }
        rows.push_str(&one);
        kept.push(field.clone());
    }
    (rows, kept, dropped)
}

fn fold(folded: &mut Option<(usize, usize)>, dropped: &[ProgressField]) {
    for field in dropped {
        let range = (field.source, field.source + 1);
        *folded = Some(match *folded {
            Some((a, b)) => (a.min(range.0), b.max(range.1)),
            None => range,
        });
    }
}

fn fold_row(range: (usize, usize)) -> String {
    format!(
        "さらに古い経過の範囲参照: message_index {}..{}（原本は history_read で参照する）\n",
        range.0, range.1
    )
}

/// The blocks of the user messages after the drawn batch's assistant message, inside the
/// range, that are not tool results: the latest instruction and the input that arrived
/// with the results, in host order and block order, so that they survive the range being
/// replaced exactly once. A tool result's own images are never promoted.
pub(super) fn carried_blocks(messages: &[Message], range: (usize, usize)) -> Vec<ContentBlock> {
    let Ok(Some((batch, _))) = latest_batch(messages, range) else {
        return Vec::new();
    };
    messages[batch + 1..range.1]
        .iter()
        .filter(|message| message.role == Role::User)
        .flat_map(|message| &message.content)
        .filter(|block| {
            matches!(
                block,
                ContentBlock::Text { .. } | ContentBlock::Image { .. }
            )
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests;
