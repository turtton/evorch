//! Phase B conversation search over the persisted index (ADR 0041 M5).
//!
//! Only runs of threads that already passed visibility enter a [`Stream`].
//! Storage returns the blocks of each scoped batch in keyset order in bounded
//! chunks, without any text filter; the caller's matcher then verifies every
//! block on re-redacted text. Routing therefore never changes what counts as a
//! match, and the work of one call is bounded by the blocks and bytes it
//! scans, not by how rare a match is.

use std::collections::VecDeque;
use std::fmt::Write as _;

use storage::thread_index::{
    BlockLocator, GUARDED_REFERENCE_VERSION, GuardedReference, GuardedSource, IndexBlockKind,
};
use storage::thread_search::{
    CandidatePosition, ConversationCandidate, ConversationScan, MAX_SEARCH_BATCH_RUNS, ScanLimits,
};

use super::normalize::{Ref, is_plan_io, is_plan_refusal, names_plan_task};
use super::{Members, STORE_ERROR, Scope};

/// Blocks fetched per statement at most.
pub(super) const CHUNK_BLOCKS: usize = 200;
/// Index text bytes fetched per statement at most (a chunk may exceed it by
/// one block).
pub(super) const CHUNK_BYTES: usize = 1024 * 1024;

/// All saved roots own their native positions. Continued roots contain copies,
/// which extraction excludes; selecting only the latest root would lose the
/// original positions. Delegated runs are optional, never roots from other threads.
/// Ordered by run ID so a cursor can resume inside the thread.
pub(super) fn scan_runs(members: &Members, include_children: bool) -> Vec<String> {
    let mut runs: Vec<String> = members
        .runs
        .iter()
        .filter(|run| include_children || run.depth == 0)
        .filter(|run| members.is_saved_member(&run.run_id))
        .map(|run| run.run_id.clone())
        .collect();
    runs.sort();
    runs.dedup();
    runs
}

/// Work done by one call: what storage handed back to the [`Stream`], and what
/// the budget charged for it. Fetched work exceeds charged work by the blocks
/// still buffered when the call ends and by the one block read ahead to record
/// where a cut resumes; that block's text is fetched with it, so a very large
/// block costs its size once more.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct ScanStats {
    pub(super) fetched_blocks: usize,
    pub(super) fetched_bytes: usize,
    pub(super) statements: usize,
    /// Blocks and bytes examined and charged to the budget (set by `search`).
    pub(super) charged_blocks: usize,
    pub(super) charged_bytes: usize,
}

/// Keyset-chunked blocks over runs in scan order, at most
/// [`MAX_SEARCH_BATCH_RUNS`] runs per statement. A block's slot is the index
/// of its run in `runs`.
pub(super) struct Stream<'s> {
    scope: &'s Scope<'s>,
    runs: Vec<String>,
    kinds: Vec<IndexBlockKind>,
    batch: usize,
    after: Option<CandidatePosition>,
    buffer: VecDeque<(usize, ConversationCandidate)>,
    stats: ScanStats,
}

impl<'s> Stream<'s> {
    /// `first_block` starts the first run at that block ID (a resumed scan).
    pub(super) fn new(
        scope: &'s Scope<'s>,
        runs: Vec<String>,
        kinds: Vec<IndexBlockKind>,
        first_block: Option<i64>,
    ) -> Self {
        Self {
            scope,
            runs,
            kinds,
            batch: 0,
            after: first_block.map(|block| CandidatePosition {
                seq: 0,
                block_id: block.saturating_sub(1),
            }),
            buffer: VecDeque::new(),
            stats: ScanStats::default(),
        }
    }

    pub(super) const fn stats(&self) -> ScanStats {
        self.stats
    }

    /// The next block without consuming it. Only when nothing is buffered a
    /// chunk is fetched, at most `min(CHUNK_*, remaining_*)` and at least one
    /// block: the caller needs the next position even with nothing left to
    /// spend, to record where a cut resumes.
    pub(super) fn peek(
        &mut self,
        remaining_blocks: usize,
        remaining_bytes: usize,
    ) -> Result<Option<&(usize, ConversationCandidate)>, String> {
        while self.buffer.is_empty() && self.batch < self.runs.len() {
            self.fetch(remaining_blocks, remaining_bytes)?;
        }
        Ok(self.buffer.front())
    }

    pub(super) fn pop(&mut self) -> Option<(usize, ConversationCandidate)> {
        self.buffer.pop_front()
    }

    fn fetch(&mut self, remaining_blocks: usize, remaining_bytes: usize) -> Result<(), String> {
        let end = (self.batch + MAX_SEARCH_BATCH_RUNS).min(self.runs.len());
        let runs = &self.runs[self.batch..end];
        let limits = ScanLimits {
            max_blocks: CHUNK_BLOCKS.min(remaining_blocks).max(1),
            max_bytes: CHUNK_BYTES.min(remaining_bytes).max(1),
        };
        let chunk = self
            .scope
            .store
            .with_database(|db| {
                db.conversation_scan_chunk(
                    &ConversationScan {
                        runs,
                        kinds: &self.kinds,
                        after: self.after,
                    },
                    limits,
                )
            })
            .map_err(|_| STORE_ERROR.to_owned())?;
        self.stats.statements += 1;
        self.stats.fetched_blocks += chunk.blocks.len();
        self.stats.fetched_bytes += chunk.scanned_bytes;
        let batch = self.batch;
        // A chunk that stopped at a limit always holds a block; the guard only
        // keeps a misbehaving store from looping forever.
        let last = chunk
            .blocks
            .last()
            .map(|block| block.position)
            .filter(|_| !chunk.exhausted);
        if let Some(last) = last {
            self.after = Some(last);
        } else {
            self.after = None;
            self.batch = end;
        }
        // Plan tool blocks stay in the buffer so the scan budget pays for every
        // row it reads; `search` skips them before matching or collecting.
        self.buffer.extend(
            chunk
                .blocks
                .into_iter()
                .map(|block| (batch + block.position.seq, block)),
        );
        Ok(())
    }
}

/// An indexed tool block that is a plan tool's input or output, or a result
/// whose tool is unknown. Index tool names are resolved at extraction, like
/// [`super::normalize`] does for the saved messages. Such a block is charged to
/// the scan budget but never matched, counted or shown.
pub(super) fn is_plan_block(block: &ConversationCandidate) -> bool {
    match block.kind {
        IndexBlockKind::ToolUse => {
            is_plan_io(false, block.tool_name.as_deref())
                || names_plan_task(block.tool_name.as_deref(), &block.text, block.truncated)
        }
        IndexBlockKind::ToolResult | IndexBlockKind::ToolError => {
            is_plan_io(true, block.tool_name.as_deref())
                || is_plan_refusal(block.tool_name.as_deref(), &block.text)
        }
        IndexBlockKind::Text | IndexBlockKind::WorkingNote => false,
    }
}

/// `run-…#<ordinal>.<block>@v1.s<snapshot>.r<source>` for a message block, or
/// `run-…#note.<seq>@v1.r<source>` for a working note. The part before `@` of
/// a message ref is the unguarded ref, which keeps working on its own.
pub(super) fn guarded_text(reference: &GuardedReference) -> String {
    let mut text = reference.run_id.clone();
    match reference.source {
        GuardedSource::Message {
            snapshot_revision,
            ordinal,
            block_index,
        } => {
            let _ = write!(
                text,
                "#{ordinal}.{block_index}@v{}.s{snapshot_revision}.r{}",
                reference.version, reference.source_revision
            );
        }
        GuardedSource::WorkingNote { note_seq } => {
            let _ = write!(
                text,
                "#note.{note_seq}@v{}.r{}",
                reference.version, reference.source_revision
            );
        }
    }
    text
}

pub(super) fn guarded(candidate: &ConversationCandidate) -> GuardedReference {
    GuardedReference {
        version: GUARDED_REFERENCE_VERSION,
        run_id: candidate.run_id.clone(),
        source_revision: candidate.source_revision,
        source: match candidate.locator {
            BlockLocator::Message {
                ordinal,
                block_index,
            } => GuardedSource::Message {
                snapshot_revision: candidate.snapshot_revision,
                ordinal,
                block_index,
            },
            BlockLocator::WorkingNote { note_seq } => GuardedSource::WorkingNote { note_seq },
        },
    }
}

/// An `around` argument: an unguarded message ref, or a revision-checked one.
pub(super) enum Around {
    Plain(Ref),
    Guarded(GuardedReference),
}

impl Around {
    pub(super) fn run_id(&self) -> String {
        match self {
            Self::Plain(reference) => reference.run_id.to_string(),
            Self::Guarded(reference) => reference.run_id.clone(),
        }
    }
}

pub(super) fn parse_around(text: &str) -> Result<Around, String> {
    let Some((locator, guard)) = text.rsplit_once('@') else {
        return text.parse().map(Around::Plain);
    };
    let invalid = || {
        "invalid thread ref; expected run-…#<ordinal>.<block>, optionally with the @v… guard thread_search returns"
            .to_owned()
    };
    let digits = |text: &str| -> Result<u64, String> {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
        text.parse().map_err(|_| invalid())
    };
    let tagged = |part: Option<&str>, tag: char| {
        digits(
            part.and_then(|part| part.strip_prefix(tag))
                .ok_or_else(invalid)?,
        )
    };
    let mut parts = guard.split('.');
    let version = u32::try_from(tagged(parts.next(), 'v')?).map_err(|_| invalid())?;
    let reference = if let Some((run, seq)) = locator.split_once("#note.") {
        let run_id: crate::RunId = run.parse().map_err(|_| invalid())?;
        GuardedReference {
            version,
            run_id: run_id.to_string(),
            source_revision: tagged(parts.next(), 'r')?,
            source: GuardedSource::WorkingNote {
                note_seq: digits(seq)?,
            },
        }
    } else {
        let plain: Ref = locator.parse().map_err(|_| invalid())?;
        let snapshot_revision = tagged(parts.next(), 's')?;
        GuardedReference {
            version,
            run_id: plain.run_id.to_string(),
            source_revision: tagged(parts.next(), 'r')?,
            source: GuardedSource::Message {
                snapshot_revision,
                ordinal: plain.ordinal,
                block_index: plain.block,
            },
        }
    };
    if parts.next().is_some() {
        return Err(invalid());
    }
    Ok(Around::Guarded(reference))
}
