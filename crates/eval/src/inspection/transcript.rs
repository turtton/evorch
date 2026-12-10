//! The conversation of a trial, read from its own database, a page at a time.
//!
//! A page is read from a cursor (`after`, `skip`): events with an id above `after` are scanned in
//! id order and the ones that belong to the root run become *rows* (a prompt, a host input, an
//! answer, a model response, a tool start). A row's text is masked first and then cut into entries
//! of at most one chunk, so the same cursor always gives the same cut.
//!
//! The cursor never moves past text that was not sent:
//! * at a row boundary `after` is the last event the page consumed (hidden events included, so a
//!   page that shows nothing still moves forward) and `skip` is 0;
//! * inside a row `after` is the id before the row's first event and `skip` the bytes of its masked
//!   text already sent;
//! * a response stored in slices that is not all there yet is left out whole, and the cursor stays
//!   in front of it;
//! * the slices of a response are always read to its end, whatever the scan budget says, so the
//!   response and what follows it are each returned once.

use std::collections::{BTreeMap, HashMap};

use event_bus::{EventKind, LifecycleEvent, MessageEvent, ToolEvent};
use storage::{Database, StorageError, StoredEvent};

/// Bounds of one page.
#[derive(Debug, Clone, Copy)]
pub struct TranscriptLimits {
    /// Entries in a page.
    pub entries: usize,
    /// Bytes of text in a page.
    pub page_bytes: usize,
    /// Events scanned before a page stops, unless it is inside a sliced response.
    pub scan_events: usize,
    /// Bytes of one row's masked text that are shown; the rest is only counted.
    pub row_bytes: usize,
    /// Bytes of one entry of a message.
    pub chunk_bytes: usize,
    /// Bytes of the summary of a tool call.
    pub tool_bytes: usize,
}

impl Default for TranscriptLimits {
    fn default() -> Self {
        Self {
            entries: 64,
            page_bytes: 128 * 1024,
            scan_events: 1024,
            row_bytes: 8 * 1024 * 1024,
            chunk_bytes: 16 * 1024,
            tool_bytes: 1024,
        }
    }
}

/// Events read at a time.
const BATCH: usize = 128;
/// Slices a stored response may have at most.
const MAX_SLICES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    User,
    Assistant,
    Tool,
}

/// The question an answer row answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerTo {
    pub question: String,
    pub heading: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptEntry {
    /// The id of the first event of the row this entry belongs to.
    pub row: i64,
    /// Where `text` starts in the row's masked text, in bytes.
    pub offset: u64,
    pub kind: RowKind,
    pub final_result: bool,
    pub tool: Option<String>,
    pub text: String,
    /// More of this row follows, in the next entry or the next page.
    pub continues: bool,
    /// Bytes of the row that are not shown (only a very large row has any).
    pub cut_bytes: u64,
    pub answer_to: Option<AnswerTo>,
}

/// Where a page starts.
#[derive(Debug, Clone, Default)]
pub struct TranscriptCursor {
    pub after: i64,
    pub skip: u64,
    /// The root run, once found.
    pub root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptPage {
    pub entries: Vec<TranscriptEntry>,
    pub next_after: i64,
    pub next_skip: u64,
    pub root: Option<String>,
    /// There is more to read right now.
    pub more: bool,
}

struct Slices {
    total: usize,
    parts: BTreeMap<usize, String>,
}

impl Slices {
    fn complete(&self) -> bool {
        self.parts.len() == self.total && self.parts.keys().copied().eq(0..self.total)
    }
}

struct Row {
    first: i64,
    last: i64,
    kind: RowKind,
    final_result: bool,
    tool: Option<String>,
    answer_to: Option<AnswerTo>,
    text: String,
    slices: Option<Slices>,
}

impl Row {
    fn incomplete(&self) -> bool {
        self.slices.as_ref().is_some_and(|s| !s.complete())
    }

    fn settle(&mut self) {
        if let Some(slices) = self.slices.take_if(|s| s.complete()) {
            self.text = slices.parts.into_values().collect();
        }
    }
}

/// What an event adds to the transcript.
enum Item {
    Hidden,
    Row {
        kind: RowKind,
        final_result: bool,
        tool: Option<String>,
        answer_to: Option<AnswerTo>,
        text: String,
    },
    Slice {
        response: String,
        index: usize,
        total: usize,
        text: String,
    },
    HostInput {
        prompt: String,
    },
}

fn first_root(db: &Database) -> Result<Option<String>, StorageError> {
    let mut root = None;
    db.for_each_event_matching(&[("Lifecycle", Some("AgentRunStarted"))], |stored| {
        if root.is_none()
            && let EventKind::Lifecycle(LifecycleEvent::AgentRunStarted {
                run_id,
                parent_run_id: None,
                ..
            }) = &stored.event.kind
        {
            root = Some(run_id.clone());
        }
    })?;
    Ok(root)
}

fn classify(stored: &StoredEvent, root: &str, limits: &TranscriptLimits) -> Item {
    let row = |kind, text: &str| Item::Row {
        kind,
        final_result: false,
        tool: None,
        answer_to: None,
        text: text.to_owned(),
    };
    match &stored.event.kind {
        EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished {
            run_id,
            prompt,
            user_text,
            ..
        }) if run_id == root => row(RowKind::User, user_text.as_deref().unwrap_or(prompt)),
        EventKind::Lifecycle(LifecycleEvent::HostInputDelivered { run_id, prompt_id })
            if run_id == root =>
        {
            Item::HostInput {
                prompt: prompt_id.clone(),
            }
        }
        EventKind::Message(MessageEvent::MessageCompleted { run_id, text })
            if run_id == root && !text.trim().is_empty() =>
        {
            row(RowKind::Assistant, text)
        }
        EventKind::Message(MessageEvent::FinalResultPublished { run_id, text })
            if run_id == root && !text.trim().is_empty() =>
        {
            Item::Row {
                kind: RowKind::Assistant,
                final_result: true,
                tool: None,
                answer_to: None,
                text: text.clone(),
            }
        }
        EventKind::Message(MessageEvent::MessagePart {
            run_id,
            response_id,
            text,
            index,
            total,
        }) if run_id == root && (1..=MAX_SLICES).contains(total) && index < total => Item::Slice {
            response: response_id.clone(),
            index: *index,
            total: *total,
            text: text.clone(),
        },
        EventKind::Tool(ToolEvent::ToolStarted {
            tool_name,
            input,
            run_id: Some(run_id),
            ..
        }) if run_id == root => {
            let summary = input
                .as_ref()
                .and_then(|input| {
                    storage::history::rows::tool_input(tool_name, input, false).summary
                })
                .unwrap_or_default();
            let mut end = summary.len().min(limits.tool_bytes.saturating_mul(4));
            while !summary.is_char_boundary(end) {
                end -= 1;
            }
            Item::Row {
                kind: RowKind::Tool,
                final_result: false,
                tool: Some(tool_name.clone()),
                answer_to: None,
                text: summary[..end].to_owned(),
            }
        }
        EventKind::Tool(ToolEvent::UserQuestionUpdated { question })
            if question.root_run_id == root
                && question.is_user_visible()
                && !question.cancelled
                && question.is_terminal() =>
        {
            match &question.answer {
                Some(answer) => Item::Row {
                    kind: RowKind::User,
                    final_result: false,
                    tool: None,
                    answer_to: Some(AnswerTo {
                        question: question.id.clone(),
                        heading: question.heading.clone(),
                    }),
                    text: answer.clone(),
                },
                None => Item::Hidden,
            }
        }
        _ => Item::Hidden,
    }
}

/// What the receipts and the prompt event say about the host inputs of the root run, read once a
/// page needs them.
struct Receipts<'a> {
    db: &'a Database,
    root: &'a str,
    loaded: Option<Vec<storage::HostInputReceipt>>,
    prompt_ns: Option<Option<i64>>,
}

impl Receipts<'_> {
    fn all(&mut self) -> Result<&[storage::HostInputReceipt], StorageError> {
        if self.loaded.is_none() {
            self.loaded = Some(self.db.host_input_receipts_for_run(self.root)?);
        }
        Ok(self.loaded.as_deref().unwrap_or_default())
    }

    fn prompt_ns(&mut self) -> Result<Option<i64>, StorageError> {
        if self.prompt_ns.is_none() {
            let mut found = None;
            let root = self.root;
            self.db.for_each_event_matching(
                &[("Lifecycle", Some("TaskPromptPublished"))],
                |stored| {
                    if found.is_none()
                        && let EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished {
                            run_id,
                            ..
                        }) = &stored.event.kind
                        && run_id == root
                    {
                        found = stored
                            .event
                            .meta
                            .wall_clock
                            .duration_since(std::time::UNIX_EPOCH)
                            .ok()
                            .and_then(|d| i64::try_from(d.as_nanos()).ok());
                    }
                },
            )?;
            self.prompt_ns = Some(found);
        }
        Ok(self.prompt_ns.flatten())
    }

    /// The text of a delivered user submission, unless it is the root's first input, which the
    /// prompt event already shows.
    fn text_of(&mut self, prompt: &str) -> Result<Option<String>, StorageError> {
        let first = self.all()?.first().cloned();
        let Some(receipt) = self
            .all()?
            .iter()
            .find(|r| r.prompt_id == prompt)
            .filter(|r| r.status == storage::HostInputStatus::Delivered)
            .cloned()
        else {
            return Ok(None);
        };
        let is_first = first.is_some_and(|first| first.prompt_id == receipt.prompt_id);
        if is_first
            && self
                .prompt_ns()?
                .is_some_and(|prompt_ns| receipt.accepted_at_ns <= prompt_ns)
        {
            return Ok(None);
        }
        Ok(Some(receipt.text))
    }
}

/// The chunks of `text` of at most `size` bytes, each from a character boundary.
fn chunks(text: &str, size: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(size.max(4));
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (head, tail) = rest.split_at(end);
        out.push(head);
        rest = tail;
    }
    out
}

/// Read one page of the root run's conversation.
///
/// `mask` hides secrets in a row's text; it must give the same answer for the same text.
///
/// # Errors
/// Fails when the database cannot be read.
pub fn read_page(
    db: &Database,
    cursor: &TranscriptCursor,
    limits: &TranscriptLimits,
    mask: &dyn Fn(&str) -> String,
) -> Result<TranscriptPage, StorageError> {
    page_in(db, cursor, limits, mask)
}

#[allow(clippy::too_many_lines)]
fn page_in(
    db: &Database,
    cursor: &TranscriptCursor,
    limits: &TranscriptLimits,
    mask: &dyn Fn(&str) -> String,
) -> Result<TranscriptPage, StorageError> {
    let nothing = |root: Option<String>| TranscriptPage {
        entries: Vec::new(),
        next_after: cursor.after,
        next_skip: cursor.skip,
        root,
        more: false,
    };
    let root = match &cursor.root {
        Some(root) => root.clone(),
        None => match first_root(db)? {
            Some(root) => root,
            None => return Ok(nothing(None)),
        },
    };
    let mut receipts = Receipts {
        db,
        root: &root,
        loaded: None,
        prompt_ns: None,
    };

    let mut rows: Vec<Row> = Vec::new();
    let mut open: HashMap<String, usize> = HashMap::new();
    let mut scanned = 0_usize;
    let mut consumed = cursor.after;
    let mut reached_end = false;
    let mut est_entries = 0_usize;
    let mut est_bytes = 0_usize;
    'read: loop {
        let batch = db.events_after(consumed, BATCH)?;
        let last_id = batch.last_id;
        let undecodable = batch.scanned.saturating_sub(batch.events.len());
        let page_end = batch.scanned < BATCH;
        for stored in &batch.events {
            let still_open = rows.iter().any(Row::incomplete);
            let full = est_entries >= limits.entries || est_bytes >= limits.page_bytes;
            if !still_open && (full || scanned >= limits.scan_events) {
                break 'read;
            }
            scanned += 1;
            consumed = stored.id;
            match classify(stored, &root, limits) {
                Item::Hidden => {}
                Item::Row {
                    kind,
                    final_result,
                    tool,
                    answer_to,
                    text,
                } => {
                    est_entries += chunks(&text, limits.chunk_bytes).len().max(1);
                    est_bytes += text.len();
                    rows.push(Row {
                        first: stored.id,
                        last: stored.id,
                        kind,
                        final_result,
                        tool,
                        answer_to,
                        text,
                        slices: None,
                    });
                }
                Item::HostInput { prompt } => {
                    if let Some(text) = receipts.text_of(&prompt)? {
                        est_entries += chunks(&text, limits.chunk_bytes).len().max(1);
                        est_bytes += text.len();
                        rows.push(Row {
                            first: stored.id,
                            last: stored.id,
                            kind: RowKind::User,
                            final_result: false,
                            tool: None,
                            answer_to: None,
                            text,
                            slices: None,
                        });
                    }
                }
                Item::Slice {
                    response,
                    index,
                    total,
                    text,
                } => {
                    let at = *open.entry(response.clone()).or_insert_with(|| {
                        rows.push(Row {
                            first: stored.id,
                            last: stored.id,
                            kind: RowKind::Assistant,
                            final_result: false,
                            tool: None,
                            answer_to: None,
                            text: String::new(),
                            slices: Some(Slices {
                                total,
                                parts: BTreeMap::new(),
                            }),
                        });
                        rows.len() - 1
                    });
                    let row = &mut rows[at];
                    row.last = stored.id;
                    if let Some(slices) = row.slices.as_mut() {
                        slices.parts.entry(index).or_insert(text);
                    }
                    let was_incomplete = row.incomplete();
                    row.settle();
                    if was_incomplete && !row.incomplete() {
                        est_entries += chunks(&row.text, limits.chunk_bytes).len().max(1);
                        est_bytes += row.text.len();
                    }
                }
            }
        }
        consumed = consumed.max(last_id);
        scanned += undecodable;
        if page_end {
            reached_end = true;
            break;
        }
    }
    // A sliced response that is not all there waits, and so does everything after it.
    let waiting = rows.iter().position(Row::incomplete);
    let mut hold = None;
    if let Some(at) = waiting {
        hold = Some(rows[at].first);
        rows.truncate(at);
    }

    let mut entries: Vec<TranscriptEntry> = Vec::new();
    let mut text_bytes = 0_usize;
    let mut skip = cursor.skip;
    let mut position: Option<(i64, u64)> = None;
    let mut emitted_all = true;
    'rows: for (at, row) in rows.iter().enumerate() {
        // The whole text is masked first and cut afterwards, so a secret that straddles a cut is
        // matched whole and never half shown.
        let masked = mask(&row.text);
        let (masked, cut) = {
            let mut end = masked.len().min(limits.row_bytes);
            while !masked.is_char_boundary(end) {
                end -= 1;
            }
            let cut = (masked.len() - end) as u64;
            let mut masked = masked;
            masked.truncate(end);
            (masked, cut)
        };
        let masked = if row.kind == RowKind::Tool {
            let mut end = masked.len().min(limits.tool_bytes);
            while !masked.is_char_boundary(end) {
                end -= 1;
            }
            masked[..end].to_owned()
        } else {
            masked
        };
        let pieces = if row.kind == RowKind::Tool {
            vec![masked.as_str()]
        } else {
            chunks(&masked, limits.chunk_bytes)
        };
        let mut offset = 0_u64;
        let count = pieces.len();
        for (n, piece) in pieces.into_iter().enumerate() {
            let start = offset;
            offset += piece.len() as u64;
            if start < skip {
                continue;
            }
            let full = entries.len() >= limits.entries
                || (!entries.is_empty() && text_bytes + piece.len() > limits.page_bytes);
            if full {
                position = Some((row.first - 1, start));
                emitted_all = false;
                break 'rows;
            }
            text_bytes += piece.len();
            let last = n + 1 == count;
            entries.push(TranscriptEntry {
                row: row.first,
                offset: start,
                kind: row.kind,
                final_result: row.final_result,
                tool: row.tool.clone(),
                text: piece.to_owned(),
                continues: !last,
                cut_bytes: if last { cut } else { 0 },
                answer_to: row.answer_to.clone(),
            });
        }
        skip = 0;
        // The row is finished; the next page may start in front of the next row.
        // Responses are stored in slices one after the other, so a row never starts inside the
        // previous one.
        position = rows
            .get(at + 1)
            .map(|next| ((next.first - 1).max(row.last), 0));
    }

    let (next_after, next_skip, more) = if !emitted_all {
        let (after, skip) = position.unwrap_or((cursor.after, cursor.skip));
        (after, skip, true)
    } else if let Some(first) = hold {
        (first - 1, 0, false)
    } else {
        (consumed, 0, !reached_end)
    };
    Ok(TranscriptPage {
        entries,
        next_after,
        next_skip,
        root: Some(root),
        more,
    })
}
