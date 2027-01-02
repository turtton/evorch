//! Ctrl+F in an open conversation (or a run tab): a bar under the header that finds a text in
//! the user and assistant messages the transcript draws, marks every hit, tells which one is
//! current, and scrolls to it.
//!
//! The text searched is the text the transcript draws, not the messages' source: every message
//! is drawn through a [`Marker`], which sees the pieces of text the viewer lays out in the
//! order it lays them out, so a hit across a style or link boundary is one hit, text that is
//! not drawn (the folded tool calls, an unread body, an image's alt text) is not searched,
//! and the count, the marks and the place scrolled to cannot disagree. The hits found while
//! a frame is drawn mark the next one.
//!
//! Older pages are not read by opening the bar or by typing. Enter on the last hit (Shift+Enter
//! on the first) while an older page exists reads the next one instead of wrapping, and goes on
//! page by page, a few at a time, until a hit turns up.
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use egui::{Color32, Ui};
use egui_commonmark::{TextMark, TextPiece};
use workbench_protocol::ids::{RunId, ThreadId};

use crate::core_client::web_shell::dom as web_dom;
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::icon_button;

pub(super) const QUERY_LABEL: &str = "Find in conversation";
const QUERY_HINT: &str = "Find in conversation";
pub(super) const BAR_HEIGHT: f32 = ROW_COMPACT + 2.0 * SP_1;
pub(super) const PREVIOUS_LABEL: &str = "Previous match";
pub(super) const NEXT_LABEL: &str = "Next match";
pub(super) const CLOSE_LABEL: &str = "Close find";
/// Older pages one Enter may read while it looks for a hit.
const SEEK_PAGES: u8 = 6;
const QUERY_WIDTH: f32 = 220.0;
/// The field of the bar among the page's elements.
const DOM_KEY: &str = "find-query";

fn query_id() -> egui::Id {
    egui::Id::unique("core-find-query")
}

/// What a bar searches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    /// The thread view of a conversation.
    Thread(ThreadId),
    /// The transcript of one run, in a run tab.
    Run(RunId),
}

/// What happened to the bar in a frame, for the caller to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Change {
    None,
    Opened,
    /// The bar that searched this target closed.
    Closed(Target),
}

/// A hit: the `occurrence`th one of the message drawn as `message`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HitKey {
    message: String,
    occurrence: usize,
}

#[derive(Debug, Clone)]
struct Hit {
    key: HitKey,
    /// Where it is in the message's drawn text, in chars.
    chars: Range<usize>,
}

/// What the transcript knows about what more could be read, as of the last frame it drew.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Scope {
    /// An older page exists.
    pub older: bool,
    /// An older page or a message body is being read.
    pub in_flight: bool,
    /// The frame asked for the next older page.
    pub issued: bool,
}

impl Scope {
    /// Something not read may hold a hit.
    fn more(self) -> bool {
        self.older || self.in_flight
    }
}

/// A search that went past the last hit (or the first) to read more, and what it started from.
#[derive(Debug)]
struct Seek {
    forward: bool,
    from: Option<HitKey>,
    known: HashSet<HitKey>,
    pages_left: u8,
}

#[derive(Debug, Default, Clone, Copy)]
struct Keys {
    next: bool,
    previous: bool,
    escape: bool,
}

#[derive(Default)]
pub(super) struct Find {
    open: bool,
    target: Option<Target>,
    /// The text of the field, which holds a conversion in progress.
    query: String,
    /// The text searched for: `query` as of the last frame no conversion was open.
    settled: String,
    composing: bool,
    /// The field held the cursor in the last frame it was drawn: Esc clears egui's focus before
    /// the frame, so it cannot be asked then.
    field_focused: bool,
    /// The bar was drawn in the last frame: Esc closes a bar that is on screen wherever the
    /// cursor is.
    bar_shown: bool,
    focus_pending: bool,
    hits: Vec<Hit>,
    /// What the hits were found in: the text searched for and the text drawn.
    signature: u64,
    searched: Vec<char>,
    current: Option<HitKey>,
    /// The current hit is to be scrolled into view by the next frame that draws it.
    reveal: bool,
    seek: Option<Seek>,
    scope: Scope,
    #[cfg(test)]
    drawn: Vec<Drawn>,
}

/// The characters of `text` as compared: lower case, with each one staying one char.
fn fold(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(only), None) => only,
        _ => c,
    }
}

fn needle_of(query: &str) -> Vec<char> {
    if query.trim().is_empty() {
        return Vec::new();
    }
    query
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { fold(c) })
        .collect()
}

/// Where `needle` (as [`needle_of`] makes it) is in `text`, in chars, ignoring case; hits
/// do not overlap.
fn find_all(text: &str, needle: &[char]) -> Vec<Range<usize>> {
    if needle.is_empty() {
        return Vec::new();
    }
    let hay: Vec<char> = text.chars().map(fold).collect();
    let mut found = Vec::new();
    let mut at = 0;
    while at + needle.len() <= hay.len() {
        if hay[at..at + needle.len()] == *needle {
            found.push(at..at + needle.len());
            at += needle.len();
        } else {
            at += 1;
        }
    }
    found
}

impl Find {
    /// The bar open for `target` and searching `query`, as after typing it.
    #[cfg(feature = "transcript-bench")]
    pub(super) fn open_for_bench(&mut self, target: Target, query: &str) {
        self.open = true;
        self.target = Some(target);
        self.query = query.to_owned();
        self.settled = query.to_owned();
    }

    #[cfg(test)]
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    /// The number of hits in what is drawn, and the place of the current one among them.
    #[cfg(test)]
    pub(super) fn position(&self) -> Option<(usize, usize)> {
        let at = self.current_index()?;
        Some((at + 1, self.hits.len()))
    }

    #[cfg(test)]
    pub(super) fn count(&self) -> usize {
        self.hits.len()
    }

    /// What the last frame drew marked, in drawing order.
    #[cfg(test)]
    pub(super) fn drawn(&self) -> &[Drawn] {
        &self.drawn
    }

    #[cfg(test)]
    pub(super) fn scope(&self) -> Scope {
        self.scope
    }

    fn current_index(&self) -> Option<usize> {
        let key = self.current.as_ref()?;
        self.hits.iter().position(|hit| &hit.key == key)
    }

    fn close(&mut self) {
        let query = std::mem::take(&mut self.query);
        let settled = std::mem::take(&mut self.settled);
        *self = Self {
            query,
            settled,
            ..Self::default()
        };
    }

    /// Closes the bar when it belongs to another thread than the one shown.
    pub(super) fn leave_other_thread(&mut self, shown: &ThreadId) {
        if matches!(&self.target, Some(Target::Thread(thread)) if thread != shown) {
            self.close();
        }
    }

    /// Before the dock is drawn. Ctrl+F (Cmd+F on macOS) opens the bar for `open_for`, unless
    /// that is `None` (a terminal or a page has the keys, a modal is up): the key is then left
    /// where it is. While the bar's field has the focus, Enter, Shift+Enter and Esc are the bar's
    /// and leave the frame's input, so Esc does not stop the chat nor close a completion. Esc is
    /// also the bar's while the bar is on screen and the cursor is elsewhere (the composer, where
    /// it would stop the chat), unless another modal or popup, a conversion in progress, or a
    /// terminal or page (`open_for` is `None`) has it.
    pub(super) fn begin_frame(&mut self, ctx: &egui::Context, open_for: Option<Target>) -> Change {
        let (for_ime, composing) =
            ctx.input(|input| super::thread_search::ime_keys(&input.events, self.composing));
        self.composing = composing;
        let modal = ctx.memory(|memory| memory.top_modal_layer()).is_some();
        let shown = std::mem::take(&mut self.bar_shown);
        let keys_free = open_for.is_some() && !modal && !egui::Popup::is_any_open(ctx);
        let mut change = Change::None;
        if let Some(target) = open_for
            && !modal
            && !for_ime
            && web_dom::consume_key_any(ctx, egui::Modifiers::COMMAND, egui::Key::F)
        {
            if self.target.as_ref() != Some(&target) {
                self.close();
            }
            self.open = true;
            self.target = Some(target);
            self.focus_pending = true;
            change = Change::Opened;
        }
        if !self.open || for_ime {
            return change;
        }
        let keys = if self.field_focused {
            Keys {
                previous: web_dom::consume_key_any(ctx, egui::Modifiers::SHIFT, egui::Key::Enter),
                next: web_dom::consume_key_any(ctx, egui::Modifiers::NONE, egui::Key::Enter),
                escape: web_dom::consume_key_any(ctx, egui::Modifiers::NONE, egui::Key::Escape),
            }
        } else if shown && keys_free {
            Keys {
                escape: web_dom::consume_key_any(ctx, egui::Modifiers::NONE, egui::Key::Escape),
                ..Keys::default()
            }
        } else {
            return change;
        };
        if keys.escape {
            let target = self.target.clone();
            self.close();
            return target.map_or(Change::None, Change::Closed);
        }
        if keys.previous {
            self.step(false);
        } else if keys.next {
            self.step(true);
        }
        change
    }

    pub(super) fn is_open_for(&self, target: &Target) -> bool {
        self.open && self.target.as_ref() == Some(target)
    }

    /// Draws the bar when it is open for `target`: the field, how many hits there are, previous,
    /// next and close, right-aligned under the header.
    pub(super) fn bar(&mut self, ui: &mut Ui, target: &Target) -> Change {
        if !self.is_open_for(target) {
            return Change::None;
        }
        let mut closed = false;
        self.bar_shown = true;
        let label = self.count_label();
        let searching = self.seek.is_some();
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(SP_2 as i8, SP_1 as i8))
            .show(ui, |ui| {
                let row = egui::vec2(ui.available_width(), ROW_COMPACT);
                ui.allocate_ui_with_layout(
                    row,
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        if icon_button(ui, icons::X, CLOSE_LABEL).clicked() {
                            closed = true;
                        }
                        if icon_button(ui, icons::CARET_DOWN, NEXT_LABEL).clicked() {
                            self.step(true);
                        }
                        if icon_button(ui, icons::CARET_UP, PREVIOUS_LABEL).clicked() {
                            self.step(false);
                        }
                        if searching {
                            ui.add(egui::Spinner::new().size(14.0));
                        }
                        if let Some(label) = label {
                            ui.label(muted(label));
                        }
                        if web_dom::available(ui.ctx()) {
                            // The page's element: egui's text edit gets no keyboard in a browser tab.
                            let focus = std::mem::take(&mut self.focus_pending);
                            let edit = web_dom::Field::line(DOM_KEY, QUERY_LABEL)
                                .hint(QUERY_HINT)
                                .focus(focus)
                                .select_all(focus)
                                .show(ui, &mut self.query, egui::vec2(QUERY_WIDTH, ROW_COMPACT));
                            self.composing = edit.composing;
                            self.field_focused = edit.focused;
                        } else {
                            let edit = ui.add(
                                egui::TextEdit::singleline(&mut self.query)
                                    .id(query_id())
                                    .hint_text(QUERY_HINT)
                                    .desired_width(QUERY_WIDTH),
                            );
                            edit.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::TextInput, true, QUERY_LABEL)
                            });
                            if std::mem::take(&mut self.focus_pending) {
                                edit.request_focus();
                                select_all(ui.ctx(), edit.id, self.query.chars().count());
                            }
                            self.field_focused = edit.has_focus() || edit.gained_focus();
                        }
                    },
                );
            });
        if !self.composing {
            self.settled.clone_from(&self.query);
        }
        if needle_of(&self.settled).is_empty() {
            self.forget_hits();
        }
        if closed {
            self.close();
            return Change::Closed(target.clone());
        }
        Change::None
    }

    fn forget_hits(&mut self) {
        self.hits.clear();
        self.current = None;
        self.seek = None;
        self.reveal = false;
        self.searched.clear();
        self.signature = 0;
    }

    /// "3/12", with a plus while more could be read; nothing before something is searched for.
    fn count_label(&self) -> Option<String> {
        if needle_of(&self.settled).is_empty() {
            return None;
        }
        let more = if self.scope.more() { "+" } else { "" };
        Some(match self.current_index() {
            Some(at) => format!("{}/{}{more}", at + 1, self.hits.len()),
            None if self.scope.more() => "No matches yet".to_owned(),
            None => "No matches".to_owned(),
        })
    }

    /// The search frame for what `target` draws, with the marks the hits found so far give.
    pub(super) fn frame(&self, target: &Target) -> Option<FindFrame> {
        if !self.open || self.target.as_ref() != Some(target) {
            return None;
        }
        let needle = needle_of(&self.settled);
        if needle.is_empty() {
            return None;
        }
        let current = self.current_index();
        let mut marks: std::collections::HashMap<String, Vec<MarkRange>> =
            std::collections::HashMap::new();
        for (at, hit) in self.hits.iter().enumerate() {
            marks
                .entry(hit.key.message.clone())
                .or_default()
                .push(MarkRange {
                    chars: hit.chars.clone(),
                    current: Some(at) == current,
                });
        }
        Some(FindFrame {
            needle,
            marks,
            reveal: self.reveal,
            seek: self.seek.as_ref().is_some_and(|seek| seek.pages_left > 0),
            collected: RefCell::new(Vec::new()),
            revealed: Cell::new(false),
            scope: Cell::new(Scope::default()),
            #[cfg(test)]
            drawn: RefCell::new(Vec::new()),
        })
    }

    /// After the transcript is drawn: finds the hits in the text it drew, and goes on with a
    /// search that is reading older pages.
    pub(super) fn end_frame(&mut self, ctx: &egui::Context, frame: FindFrame) {
        let FindFrame {
            needle,
            collected,
            revealed,
            scope,
            #[cfg(test)]
            drawn,
            ..
        } = frame;
        self.scope = scope.get();
        #[cfg(test)]
        {
            self.drawn = drawn.into_inner();
        }
        if revealed.get() && !ctx.will_discard() {
            self.reveal = false;
        }
        let collected = collected.into_inner();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        needle.hash(&mut hasher);
        collected.hash(&mut hasher);
        let signature = hasher.finish();
        if signature != self.signature || needle != self.searched {
            let new_search = needle != self.searched;
            self.signature = signature;
            self.searched = needle;
            self.rebuild(&collected, new_search);
            ctx.request_repaint();
        }
        self.continue_seek();
    }

    fn rebuild(&mut self, collected: &[(String, String)], new_search: bool) {
        let before = self.current_index();
        self.hits = collected
            .iter()
            .flat_map(|(message, text)| {
                find_all(text, &self.searched)
                    .into_iter()
                    .enumerate()
                    .map(|(occurrence, chars)| Hit {
                        key: HitKey {
                            message: message.clone(),
                            occurrence,
                        },
                        chars,
                    })
            })
            .collect();
        if new_search {
            self.current = self.hits.first().map(|hit| hit.key.clone());
            self.reveal = self.current.is_some();
            return;
        }
        if self.current_index().is_none() {
            let kept = before.map_or(0, |at| at.min(self.hits.len().saturating_sub(1)));
            self.current = self.hits.get(kept).map(|hit| hit.key.clone());
            self.reveal = self.current.is_some() && before.is_none();
        }
    }

    fn select(&mut self, at: usize) {
        self.current = self.hits.get(at).map(|hit| hit.key.clone());
        self.reveal = true;
    }

    /// Enter (`forward`) or Shift+Enter: the next hit or the previous one, wrapping at the ends,
    /// unless there is more to read: the search reads on first.
    fn step(&mut self, forward: bool) {
        self.seek = None;
        let at = self.current_index();
        let wraps = match at {
            None => true,
            Some(at) if forward => at + 1 == self.hits.len(),
            Some(at) => at == 0,
        };
        if wraps && self.scope.more() {
            self.seek = Some(Seek {
                forward,
                from: self.current.clone(),
                known: self.hits.iter().map(|hit| hit.key.clone()).collect(),
                pages_left: SEEK_PAGES,
            });
            return;
        }
        self.wrap_to(forward);
    }

    fn wrap_to(&mut self, forward: bool) {
        let len = self.hits.len();
        if len == 0 {
            return;
        }
        let next = match (self.current_index(), forward) {
            (None, true) => 0,
            (None, false) => len - 1,
            (Some(at), true) => (at + 1) % len,
            (Some(at), false) => (at + len - 1) % len,
        };
        self.select(next);
    }

    /// A search that read on: lands on the hit that turned up, or wraps once nothing is left to
    /// read, and stops after a few pages.
    fn continue_seek(&mut self) {
        let Some(seek) = &mut self.seek else {
            return;
        };
        if self.scope.issued {
            seek.pages_left = seek.pages_left.saturating_sub(1);
        }
        let fresh: Vec<usize> = self
            .hits
            .iter()
            .enumerate()
            .filter(|(_, hit)| !seek.known.contains(&hit.key))
            .map(|(at, _)| at)
            .collect();
        let from = seek
            .from
            .as_ref()
            .and_then(|key| self.hits.iter().position(|hit| &hit.key == key));
        let forward = seek.forward;
        if !fresh.is_empty() {
            let landed = if forward {
                fresh
                    .iter()
                    .copied()
                    .find(|at| from.is_none_or(|from| *at > from))
                    .unwrap_or(fresh[0])
            } else {
                fresh
                    .iter()
                    .copied()
                    .rev()
                    .find(|at| from.is_none_or(|from| *at < from))
                    .unwrap_or(fresh[fresh.len() - 1])
            };
            self.seek = None;
            self.select(landed);
        } else if !self.scope.more() {
            self.seek = None;
            self.wrap_to(forward);
        } else if seek.pages_left == 0 && !self.scope.in_flight {
            self.seek = None;
        }
    }
}

fn select_all(ctx: &egui::Context, id: egui::Id, chars: usize) {
    if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(chars),
            )));
        state.store(ctx, id);
    }
}

#[derive(Debug, Clone)]
struct MarkRange {
    chars: Range<usize>,
    current: bool,
}

/// One frame of the transcript's search: the marks to draw, and what the drawing found.
pub(super) struct FindFrame {
    needle: Vec<char>,
    marks: std::collections::HashMap<String, Vec<MarkRange>>,
    reveal: bool,
    seek: bool,
    collected: RefCell<Vec<(String, String)>>,
    revealed: Cell<bool>,
    scope: Cell<Scope>,
    #[cfg(test)]
    drawn: RefCell<Vec<Drawn>>,
}

/// A part of a message drawn marked, for the tests.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Drawn {
    pub message: String,
    pub text: String,
    pub current: bool,
    pub revealed: bool,
}

impl FindFrame {
    #[cfg(test)]
    pub(super) fn with_mark(message: String, chars: Range<usize>, reveal: bool) -> Self {
        Self {
            needle: vec!['a'],
            marks: [(
                message,
                vec![MarkRange {
                    chars,
                    current: reveal,
                }],
            )]
            .into(),
            reveal,
            seek: false,
            collected: RefCell::new(Vec::new()),
            revealed: Cell::new(false),
            scope: Cell::new(Scope::default()),
            drawn: RefCell::new(Vec::new()),
        }
    }

    /// The frame is to read the next older page, if one can be read now.
    pub(super) fn seeking(&self) -> bool {
        self.seek
    }

    /// What the transcript could still read, and whether it asked for a page.
    pub(super) fn report(&self, scope: Scope) {
        self.scope.set(scope);
    }

    /// A message drawn so far scrolled the current hit into view.
    pub(super) fn revealed(&self) -> bool {
        self.revealed.get()
    }

    /// The marker of the message drawn as `message`.
    pub(super) fn marker(&self, message: String) -> Marker<'_> {
        Marker {
            frame: self,
            ranges: self.marks.get(&message).map_or(&[], Vec::as_slice),
            message,
            at: Cell::new(0),
            next: Cell::new(0),
            text: RefCell::new(String::new()),
            revealed: Cell::new(false),
        }
    }
}

/// The marks of one message, fed the text of the message as it is drawn.
pub(super) struct Marker<'f> {
    frame: &'f FindFrame,
    message: String,
    ranges: &'f [MarkRange],
    /// Chars of the message's text drawn so far.
    at: Cell<usize>,
    /// The first of `ranges` that may reach text not drawn yet: the ranges are in text order
    /// and do not overlap, so what ended before the piece at hand is never looked at again.
    next: Cell<usize>,
    text: RefCell<String>,
    revealed: Cell<bool>,
}

/// Byte offsets of char indices in one text, asked for in non-decreasing order, so that a
/// text with many marks is walked once.
struct ByteOffsets<'t> {
    text: &'t str,
    chars: std::str::CharIndices<'t>,
    seen: usize,
    byte: usize,
}

impl<'t> ByteOffsets<'t> {
    fn new(text: &'t str) -> Self {
        Self {
            text,
            chars: text.char_indices(),
            seen: 0,
            byte: 0,
        }
    }

    fn at(&mut self, chars: usize) -> usize {
        debug_assert!(chars >= self.seen, "offsets are asked for in order");
        while self.seen < chars {
            self.seen += 1;
            self.byte = self
                .chars
                .next()
                .map_or(self.text.len(), |(at, c)| at + c.len_utf8());
        }
        self.byte
    }
}

pub(super) fn current_fill() -> Color32 {
    palette().ACCENT.gamma_multiply(0.85)
}

/// The text on [`current_fill`], whatever color it has elsewhere: `TEXT_MUTED`, links and
/// syntax colors are too close to the fill to be read on it.
pub(super) fn current_text() -> Color32 {
    palette().ACCENT_FG
}

pub(super) fn other_fill() -> Color32 {
    palette().search_match()
}

/// The text on [`other_fill`], for the same reason as [`current_text`].
pub(super) fn other_text() -> Color32 {
    palette().TEXT
}

impl Marker<'_> {
    /// For the viewer's `text_marks_fn`.
    pub(super) fn marks(&self, piece: TextPiece<'_>) -> Vec<TextMark> {
        let (text, drawn) = match piece {
            TextPiece::Text(text) => (text, true),
            TextPiece::Space => (" ", true),
            TextPiece::Break => ("\n", false),
        };
        let start = self.at.get();
        let len = text.chars().count();
        self.at.set(start + len);
        self.text.borrow_mut().push_str(text);
        if !drawn {
            return Vec::new();
        }
        let end = start + len;
        let mut first = self.next.get();
        while self
            .ranges
            .get(first)
            .is_some_and(|range| range.chars.end <= start)
        {
            first += 1;
        }
        self.next.set(first);
        let mut offsets = ByteOffsets::new(text);
        let mut marks = Vec::new();
        for range in self.ranges[first..]
            .iter()
            .take_while(|range| range.chars.start < end)
        {
            let reveal = range.current && self.frame.reveal && !self.revealed.replace(true);
            if reveal {
                self.frame.revealed.set(true);
            }
            let from = offsets.at(range.chars.start.max(start) - start);
            let to = offsets.at(range.chars.end.min(end) - start);
            #[cfg(test)]
            self.frame.drawn.borrow_mut().push(Drawn {
                message: self.message.clone(),
                text: text[from..to].to_owned(),
                current: range.current,
                revealed: reveal,
            });
            let (fill, color) = if range.current {
                (current_fill(), current_text())
            } else {
                (other_fill(), other_text())
            };
            marks.push(TextMark {
                range: from..to,
                fill,
                color: Some(color),
                reveal,
            });
        }
        marks
    }
}

impl Drop for Marker<'_> {
    fn drop(&mut self) {
        let text = std::mem::take(&mut *self.text.borrow_mut());
        self.frame
            .collected
            .borrow_mut()
            .push((std::mem::take(&mut self.message), text));
    }
}

#[cfg(test)]
mod tests;
