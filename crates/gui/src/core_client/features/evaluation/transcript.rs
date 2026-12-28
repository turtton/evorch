//! The window of one trial's conversation that the screen holds.
//!
//! The core answers a conversation page by page from a cursor that only goes forward. This keeps
//! the pages read, a bounded window of them, and what is needed to move the window without losing
//! or repeating a row: where each page began, the first row key of each, and which question's
//! answer was shown first.
//!
//! Nothing here asks the core or draws: the screen asks what to read next ([`Transcript::next_ask`])
//! and hands the answer back, so every rule below is tested without a screen.
use std::collections::{HashMap, VecDeque};

use workbench_protocol::{
    management::ArtifactPresence,
    namespaces::evaluation::{
        EvaluationProblemKind, EvaluationTranscriptCursor, EvaluationTranscriptEntry,
        EvaluationTranscriptPage, GetEvaluationTranscript,
    },
};

use super::Read;
use crate::panes::evaluation_trial_widgets::TranscriptRow;

/// Entries the window holds before it moves: sixteen full pages.
pub const SOFT_ENTRIES: usize = 16 * 64;
/// Bytes of text the window holds before it moves: sixteen full pages.
pub const SOFT_BYTES: usize = 16 * 128 * 1024;

/// How big the window may be, and when it moves.
#[derive(Debug, Clone, Copy)]
pub struct Caps {
    pub entries: usize,
    pub bytes: usize,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            entries: SOFT_ENTRIES,
            bytes: SOFT_BYTES,
        }
    }
}

/// The place of an entry in the conversation: its row and where it starts in the row.
pub type Key = (u64, u32);

fn key_of(entry: &EvaluationTranscriptEntry) -> Key {
    (entry.row, entry.offset)
}

/// One answer of the core, as read.
#[derive(Debug)]
pub struct Page {
    entries: Vec<EvaluationTranscriptEntry>,
    bytes: usize,
}

impl Page {
    fn new(entries: Vec<EvaluationTranscriptEntry>) -> Self {
        let bytes = entries.iter().map(|entry| entry.text.len()).sum();
        Self { entries, bytes }
    }
}

/// What a read of the conversation is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The page after the newest one held.
    Forward,
    /// The page before the first one in the window.
    Earlier,
    /// The page after the last one in the window, which is not the newest.
    Later,
    /// The newest page that was read, again: the window moves to the end.
    Latest,
}

/// A read that was sent and is not answered yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub kind: Kind,
    pub after: Option<EvaluationTranscriptCursor>,
}

/// Why nothing is shown of a conversation that cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unreadable {
    /// There is no database to read, or it cannot be read yet.
    Missing,
    Problem(EvaluationProblemKind),
}

/// What the screen asks the window to do on the person's behalf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Earlier,
    Later,
    Latest,
}

/// Where the scroll area was seen and where it is to go.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scroll {
    /// The reader is at the end of what is shown (true until the area has been seen). Once
    /// false it turns true only when the reader scrolls to the end or asks for it, not when a
    /// change of width clamps the view to a shorter content.
    pub at_bottom: bool,
    /// Go to the end once.
    pub bottom_once: bool,
    /// Bring this row into view once: its top, or its bottom.
    pub to_row: Option<(u64, bool)>,
    /// The width the rows were last laid out at.
    pub width: Option<f32>,
    /// The row at the top of the view, and how far down it the view starts, as a part of its height.
    pub anchor: Option<(u64, f32)>,
    /// The offset that puts the anchor row back where it was once the width has changed.
    pub restore: Option<f32>,
}

impl Default for Scroll {
    fn default() -> Self {
        Self {
            at_bottom: true,
            bottom_once: false,
            to_row: None,
            width: None,
            anchor: None,
            restore: None,
        }
    }
}

#[derive(Default)]
pub struct Transcript {
    pub pages: VecDeque<Page>,
    /// The number of the first page of the window among all the pages begun.
    pub lo: usize,
    /// Where each page begun started; `None` is the start of the conversation.
    starts: Vec<Option<EvaluationTranscriptCursor>>,
    /// The key of the first entry of each page begun.
    keys: Vec<Key>,
    /// Where the next forward read goes on from.
    tip: Option<EvaluationTranscriptCursor>,
    /// The last answer said that nothing more could be read at that moment.
    pub caught_up: bool,
    /// A first read was asked since the conversation was opened or read again from its start.
    pub requested: bool,
    /// Question id → the row of its first answer. Kept while the trial is open, whatever the
    /// window drops, so that a later update of the same question is not shown again.
    answers: HashMap<String, u64>,
    pub unreadable: Option<Unreadable>,
    pub read: Read,
    request: Option<GetEvaluationTranscript>,
    pub inflight: Option<Ask>,
    pub last_ask: Option<std::time::Instant>,
    pub rows: Vec<TranscriptRow>,
    rows_dirty: bool,
    pub scroll: Scroll,
    pub wanted: Option<Move>,
    /// The next forward page is read because the person asked for later lines: the window moves.
    shift: bool,
    pub caps: Caps,
}

impl Transcript {
    pub fn with_caps(caps: Caps) -> Self {
        Self {
            caps,
            ..Self::default()
        }
    }

    /// The window ends at the newest page read: what is appended is what the person follows.
    pub fn at_newest(&self) -> bool {
        self.lo + self.pages.len() >= self.starts.len()
    }

    /// Nothing is held (the window may still be waiting for its first page).
    pub fn is_empty(&self) -> bool {
        self.pages.iter().all(|page| page.entries.is_empty())
    }

    pub fn has_earlier(&self) -> bool {
        self.lo > 0
    }

    /// There is more below the window that only the person's asking reads: pages already read, or
    /// the next ones of a conversation that is read from its start and whose window is full.
    pub fn has_later(&self, live: bool) -> bool {
        !self.at_newest() || (!live && !self.caught_up && self.full())
    }

    pub fn size(&self) -> (usize, usize) {
        self.pages.iter().fold((0, 0), |(entries, bytes), page| {
            (entries + page.entries.len(), bytes + page.bytes)
        })
    }

    fn over_soft(&self) -> bool {
        let (entries, bytes) = self.size();
        entries > self.caps.entries || bytes > self.caps.bytes
    }

    fn at_hard(&self) -> bool {
        let (entries, bytes) = self.size();
        entries >= self.caps.entries.saturating_mul(2) || bytes >= self.caps.bytes.saturating_mul(2)
    }

    fn full(&self) -> bool {
        let (entries, bytes) = self.size();
        entries >= self.caps.entries || bytes >= self.caps.bytes
    }

    /// The window cannot take more at its end while the person reads above it: it has grown to
    /// twice its size, and only reading to the end lets it drop the lines read.
    pub fn paused(&self, live: bool) -> bool {
        live && self.at_newest() && !self.scroll.at_bottom && self.at_hard()
    }

    /// Whether the next forward read may be made. A trial that runs (or has just ended) is
    /// followed: the window drops its oldest lines once the reader is at its end, and grows, up
    /// to twice its size, while they are above it. Any other conversation is read from its start
    /// until the window is full.
    pub fn can_forward(&self, live: bool) -> bool {
        self.at_newest()
            && if live {
                self.scroll.at_bottom || !self.at_hard()
            } else {
                !self.full()
            }
    }

    /// The next read to make, if any: `live` is a trial that runs or has just ended, `due` that
    /// the poll interval has passed. Never asks while a read is on its way.
    pub fn next_ask(&mut self, live: bool, due: bool) -> Option<Ask> {
        if self.inflight.is_some() {
            return None;
        }
        if !self.requested {
            return Some(Ask {
                kind: Kind::Forward,
                after: self.tip.clone(),
            });
        }
        if let Some(wanted) = self.wanted.take()
            && let Some(ask) = self.ask_for(wanted)
        {
            return Some(ask);
        }
        if self.at_newest() && self.can_forward(live) && (!self.caught_up || (live && due)) {
            return Some(Ask {
                kind: Kind::Forward,
                after: self.tip.clone(),
            });
        }
        None
    }

    fn ask_for(&mut self, wanted: Move) -> Option<Ask> {
        match wanted {
            Move::Earlier if self.lo > 0 => Some(Ask {
                kind: Kind::Earlier,
                after: self.starts[self.lo - 1].clone(),
            }),
            Move::Later => {
                let next = self.lo + self.pages.len();
                if next < self.starts.len() {
                    Some(Ask {
                        kind: Kind::Later,
                        after: self.starts[next].clone(),
                    })
                } else if self.at_newest() && !self.caught_up {
                    self.shift = true;
                    Some(Ask {
                        kind: Kind::Forward,
                        after: self.tip.clone(),
                    })
                } else {
                    None
                }
            }
            Move::Latest if !self.starts.is_empty() && !self.at_newest() => Some(Ask {
                kind: Kind::Latest,
                after: self.starts[self.starts.len() - 1].clone(),
            }),
            _ => None,
        }
    }

    /// Reads again from the start of the window (the last read of it failed, or had nothing to
    /// show): what is held is
    /// dropped and the window is read forward from where it began.
    pub fn restart_window(&mut self) {
        let start = self.starts.get(self.lo).cloned().flatten();
        self.pages.clear();
        self.starts.truncate(self.lo);
        self.keys.truncate(self.lo);
        self.tip = start;
        self.caught_up = false;
        self.requested = false;
        self.inflight = None;
        self.wanted = None;
        self.shift = false;
        self.unreadable = None;
        self.rows.clear();
        self.rows_dirty = false;
        self.read.forget();
        self.request = None;
        self.scroll = Scroll::default();
    }

    pub fn request(&self) -> Option<&GetEvaluationTranscript> {
        self.request.as_ref()
    }

    pub fn set_request(&mut self, request: GetEvaluationTranscript, ask: Ask) {
        self.requested = true;
        self.request = Some(request);
        self.inflight = Some(ask);
    }

    /// A read failed as a whole (not the page's own `presence`).
    pub fn failed(&mut self) {
        self.inflight = None;
        self.shift = false;
        self.caught_up = true;
    }

    fn note_answers(&mut self, entries: &[EvaluationTranscriptEntry]) {
        for entry in entries {
            if let Some(answer) = &entry.answer_to {
                self.answers
                    .entry(answer.question.clone())
                    .or_insert(entry.row);
            }
        }
    }

    /// The answer to the read `ask`. Anything the screen no longer waits for was dropped before.
    pub fn accept(&mut self, ask: &Ask, page: EvaluationTranscriptPage, live: bool) {
        self.inflight = None;
        self.unreadable = match (page.presence, page.problem) {
            (ArtifactPresence::Present, _) => None,
            (ArtifactPresence::Problem, Some(kind)) => Some(Unreadable::Problem(kind)),
            _ => Some(Unreadable::Missing),
        };
        if page.presence != ArtifactPresence::Present {
            // What was read stays: the next read may find the database again.
            if ask.kind == Kind::Forward {
                self.caught_up = true;
            }
            return;
        }
        match ask.kind {
            Kind::Forward => self.accept_forward(ask, page, live),
            Kind::Earlier => self.accept_earlier(page),
            Kind::Later => self.accept_later(page, false),
            Kind::Latest => self.accept_later(page, true),
        }
        self.rows_dirty = true;
    }

    fn accept_forward(&mut self, ask: &Ask, page: EvaluationTranscriptPage, live: bool) {
        self.tip = Some(page.next);
        self.caught_up = !page.more;
        let shift = std::mem::take(&mut self.shift);
        let last = self
            .pages
            .back()
            .and_then(|page| page.entries.last())
            .map(key_of);
        let entries: Vec<_> = page
            .entries
            .into_iter()
            .filter(|entry| last.is_none_or(|last| key_of(entry) > last))
            .collect();
        if entries.is_empty() {
            return;
        }
        self.note_answers(&entries);
        self.starts.push(ask.after.clone());
        self.keys.push(key_of(&entries[0]));
        let first_row = entries[0].row;
        self.pages.push_back(Page::new(entries));
        // The reader at the end of a followed conversation has the oldest lines dropped; one
        // above the end keeps every line where it is. A reader who asked for later lines gets
        // the window moved on.
        if (live && self.scroll.at_bottom) || shift {
            while self.over_soft() && self.pages.len() > 1 {
                self.pages.pop_front();
                self.lo += 1;
            }
        }
        if shift {
            self.scroll.to_row = Some((first_row, true));
        }
    }

    fn accept_earlier(&mut self, page: EvaluationTranscriptPage) {
        let Some(limit) = self.pages.front().and_then(|first| first.entries.first()) else {
            return;
        };
        let limit = key_of(limit);
        let entries: Vec<_> = page
            .entries
            .into_iter()
            .filter(|entry| key_of(entry) < limit)
            .collect();
        self.note_answers(&entries);
        let shown = entries.last().map(|entry| entry.row);
        self.pages.push_front(Page::new(entries));
        self.lo -= 1;
        while self.over_soft() && self.pages.len() > 1 {
            self.pages.pop_back();
        }
        if let Some(row) = shown {
            self.scroll.to_row = Some((row, false));
        }
    }

    /// `latest`: the page replaces the window; otherwise it follows it.
    fn accept_later(&mut self, page: EvaluationTranscriptPage, latest: bool) {
        let number = if latest {
            self.starts.len().saturating_sub(1)
        } else {
            self.lo + self.pages.len()
        };
        let is_newest = number + 1 >= self.starts.len();
        let limit = (!is_newest).then(|| self.keys[number + 1]);
        let entries: Vec<_> = page
            .entries
            .into_iter()
            .filter(|entry| limit.is_none_or(|limit| key_of(entry) < limit))
            .collect();
        self.note_answers(&entries);
        if is_newest {
            self.tip = Some(page.next);
            self.caught_up = !page.more;
        }
        let first_row = entries.first().map(|entry| entry.row);
        if latest {
            self.pages.clear();
            self.lo = number;
        }
        self.pages.push_back(Page::new(entries));
        while self.over_soft() && self.pages.len() > 1 {
            self.pages.pop_front();
            self.lo += 1;
        }
        if latest {
            self.scroll.bottom_once = true;
        } else if let Some(row) = first_row {
            self.scroll.to_row = Some((row, true));
        }
    }

    /// The rows to draw, joined from the entries of the window.
    pub fn rows(&mut self) -> &[TranscriptRow] {
        if self.rows_dirty {
            self.rows = self.build_rows();
            self.rows_dirty = false;
        }
        &self.rows
    }

    fn build_rows(&self) -> Vec<TranscriptRow> {
        let mut rows: Vec<TranscriptRow> = Vec::new();
        let mut hidden: Option<u64> = None;
        let mut first = true;
        for entry in self.pages.iter().flat_map(|page| &page.entries) {
            if let Some(row) = rows.last_mut().filter(|row| row.row == entry.row) {
                row.text.push_str(&entry.text);
                row.cut_bytes = entry.cut_bytes;
                continue;
            }
            if hidden == Some(entry.row) {
                continue;
            }
            if let Some(answer) = &entry.answer_to
                && self.answers.get(&answer.question) != Some(&entry.row)
            {
                // A later update of a question already shown.
                hidden = Some(entry.row);
                first = false;
                continue;
            }
            rows.push(TranscriptRow {
                row: entry.row,
                kind: entry.kind,
                final_result: entry.final_result,
                tool: entry.tool.clone(),
                text: entry.text.clone(),
                answer_heading: entry
                    .answer_to
                    .as_ref()
                    .map(|answer| answer.heading.clone()),
                cut_bytes: entry.cut_bytes,
                begins_earlier: first && entry.offset > 0,
            });
            first = false;
        }
        rows
    }
}
