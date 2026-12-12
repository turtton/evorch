//! Clickable conversation ids in an assistant message.
//!
//! The message text is never changed. Preparing it (on a cache miss only) rewrites a copy
//! for drawing: an id the text names becomes `[id](evorch://kind/id)`, and the links this
//! scheme already holds are collected. The scheme is private to the viewer: no link here is
//! handed to the desktop. The viewer's link hooks take the click, so the shell learns which
//! conversation was asked for and never sees an `OpenUrl`.
//!
//! Ids are found as whole tokens in prose only. A token is a maximal run of `[A-Za-z0-9_-]`
//! in the source text, so a longer identifier never yields a part of itself, and a path or
//! URL (`/`, `\`, `.` or `@` around it) is left alone. Unicode word boundaries play no part,
//! so an id followed by Japanese text is still found.

use egui::Context;
use egui_commonmark::CommonMarkCache;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// The longest id the protocol accepts.
const MAX_ID_BYTES: usize = workbench_protocol::limits::MAX_ID_BYTES;
const SCHEME: &str = "evorch://";

/// What a conversation link asks to open. The id is not yet looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationTarget {
    /// A lane, by lane id (`lane-run-…`): its thread is the ledger's to say.
    Lane(String),
    /// A conversation, by thread id.
    Thread(String),
    /// A run, by run id: its own thread is opened.
    Run(String),
}

impl ConversationTarget {
    fn destination(&self) -> String {
        let (kind, id) = match self {
            Self::Lane(id) => ("lane", id),
            Self::Thread(id) => ("thread", id),
            Self::Run(id) => ("run", id),
        };
        format!("{SCHEME}{kind}/{id}")
    }

    fn id(&self) -> &String {
        match self {
            Self::Lane(id) | Self::Thread(id) | Self::Run(id) => id,
        }
    }
}

/// An internal link found in a message and the destination it is drawn with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ConversationLink {
    pub destination: String,
    pub target: ConversationTarget,
    /// A bare uuid names a conversation only when the client holds that thread, which
    /// is decided each time it is drawn (the threads change, the prepared text does not).
    pub known_only: bool,
}

impl ConversationLink {
    fn bytes(&self) -> usize {
        size_of::<Self>() + self.destination.capacity() + self.target.id().capacity()
    }
}

/// Text drawn instead of a source, with the links it holds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Linked {
    pub markdown: String,
    pub links: Vec<ConversationLink>,
}

impl Linked {
    pub(super) fn bytes(&self) -> usize {
        size_of::<Self>() + self.markdown.capacity() + links_bytes(&self.links)
    }
}

pub(super) fn links_bytes(links: &[ConversationLink]) -> usize {
    links.iter().map(ConversationLink::bytes).sum()
}

/// `evorch://{lane|thread|run}/{id}`, exactly: no further path, query, fragment or escape.
pub(super) fn parse_destination(destination: &str) -> Option<ConversationTarget> {
    let rest = destination.strip_prefix(SCHEME)?;
    let (kind, id) = rest.split_once('/')?;
    let safe = !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if !safe {
        return None;
    }
    let id = id.to_owned();
    match kind {
        "lane" => Some(ConversationTarget::Lane(id)),
        "thread" => Some(ConversationTarget::Thread(id)),
        "run" => Some(ConversationTarget::Run(id)),
        _ => None,
    }
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// `run-` and 26 lowercase Crockford base32 digits (the first at most 7: a 128-bit value).
fn is_run_id(text: &str) -> bool {
    let Some(digits) = text.strip_prefix("run-") else {
        return false;
    };
    let digits = digits.as_bytes();
    digits.len() == 26
        && matches!(digits[0], b'0'..=b'7')
        && digits[1..]
            .iter()
            .all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'h' | b'j' | b'k' | b'm' | b'n' | b'p'..=b't' | b'v'..=b'z'))
}

/// A lowercase hyphenated uuid v4.
fn is_uuid_v4(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => *byte == b'-',
            14 => *byte == b'4',
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// What a whole token names, if it is an id, and whether the thread must be known.
fn classify(token: &str) -> Option<(ConversationTarget, bool)> {
    if token.len() > MAX_ID_BYTES {
        return None;
    }
    let id = token.to_owned();
    if token.strip_prefix("lane-thread-").is_some_and(is_run_id)
        || token.strip_prefix("escalation-").is_some_and(is_run_id)
    {
        return Some((ConversationTarget::Thread(id), false));
    }
    if token.strip_prefix("lane-").is_some_and(is_run_id) {
        return Some((ConversationTarget::Lane(id), false));
    }
    if is_run_id(token) {
        return Some((ConversationTarget::Run(id), false));
    }
    if is_uuid_v4(token) || token.strip_prefix("cli-").is_some_and(is_uuid_v4) {
        return Some((ConversationTarget::Thread(id), true));
    }
    None
}

/// Whether the token at `start..end` of `source` sits in a path, URL or address.
fn inside_address(source: &str, start: usize, end: usize) -> bool {
    let bytes = source.as_bytes();
    let before = start.checked_sub(1).map(|at| bytes[at]);
    if matches!(before, Some(b'.' | b'@')) {
        return true;
    }
    // The delimiter may be a multi-byte space (U+3000, NBSP): step over its whole length.
    let word_start = source[..start]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace() || matches!(c, '(' | '[' | '<' | '"' | '\'' | '`'))
        .map_or(0, |(at, c)| at + c.len_utf8());
    if source[word_start..start].contains(['/', '\\']) {
        return true;
    }
    match bytes.get(end) {
        Some(b'/' | b'\\' | b'@') => true,
        // A full stop ends a sentence; `.json` continues a file name.
        Some(b'.') => bytes.get(end + 1).is_some_and(|next| is_word(*next)),
        _ => false,
    }
}

fn parser_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_DEFINITION_LIST
}

fn add(links: &mut Vec<ConversationLink>, link: ConversationLink) {
    match links
        .iter_mut()
        .find(|known| known.destination == link.destination)
    {
        // An explicit link to the same place makes the destination live for any thread.
        Some(known) => known.known_only &= link.known_only,
        None => links.push(link),
    }
}

/// The ids `source` names in prose become links; the internal links it already holds are
/// collected. `None` when there is nothing to draw differently.
pub(super) fn linkify(source: &str) -> Option<Linked> {
    let bytes = source.as_bytes();
    let mut links: Vec<ConversationLink> = Vec::new();
    // Edits to the source: byte range and what replaces it.
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut skipped = 0_usize;
    let mut code_block = false;
    let events: Vec<_> = Parser::new_ext(source, parser_options())
        .into_offset_iter()
        .collect();
    for (index, (event, range)) in events.iter().enumerate() {
        let range = range.clone();
        match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                skipped += 1;
                if let Some(target) = parse_destination(dest_url) {
                    add(
                        &mut links,
                        ConversationLink {
                            destination: dest_url.to_string(),
                            target,
                            known_only: false,
                        },
                    );
                }
            }
            Event::Start(Tag::Image { .. }) => skipped += 1,
            Event::End(TagEnd::Link | TagEnd::Image) => skipped = skipped.saturating_sub(1),
            Event::Start(Tag::CodeBlock(_)) => code_block = true,
            Event::End(TagEnd::CodeBlock) => code_block = false,
            Event::Code(code) if skipped == 0 && !code_block => {
                if let Some((target, known_only)) = classify(code) {
                    let destination = target.destination();
                    edits.push((
                        range.start,
                        range.end,
                        format!("[{}]({destination})", &source[range.clone()]),
                    ));
                    add(
                        &mut links,
                        ConversationLink {
                            destination,
                            target,
                            known_only,
                        },
                    );
                }
            }
            Event::Text(_) if skipped == 0 && !code_block => {
                // The `_` of `_id_` is the emphasis, not part of the identifier; the same
                // byte between two text events is a literal underscore.
                let opens = index
                    .checked_sub(1)
                    .is_some_and(|before| is_emphasis(&events[before].0, true));
                let closes = events
                    .get(index + 1)
                    .is_some_and(|after| is_emphasis(&after.0, false));
                let mut at = range.start;
                while at < range.end {
                    if !is_word(bytes[at]) {
                        at += 1;
                        continue;
                    }
                    let start = at;
                    let mut end = at;
                    while end < if closes { range.end } else { bytes.len() } && is_word(bytes[end])
                    {
                        end += 1;
                    }
                    at = end;
                    // A run that began before this text, or goes on after it, is part of a
                    // longer identifier (`_` and `*` split text events).
                    let whole =
                        start == 0 || !is_word(bytes[start - 1]) || (opens && start == range.start);
                    if !whole || end > range.end {
                        continue;
                    }
                    let token = &source[start..end];
                    if let Some((target, known_only)) = classify(token)
                        && !inside_address(source, start, end)
                    {
                        let destination = target.destination();
                        edits.push((start, end, format!("[{token}]({destination})")));
                        add(
                            &mut links,
                            ConversationLink {
                                destination,
                                target,
                                known_only,
                            },
                        );
                    }
                }
            }
            _ => {}
        }
    }
    if links.is_empty() {
        return None;
    }
    let mut markdown = String::with_capacity(source.len() + edits.len() * 64);
    let mut last = 0;
    for (start, end, replacement) in edits {
        markdown.push_str(&source[last..start]);
        markdown.push_str(&replacement);
        last = end;
    }
    markdown.push_str(&source[last..]);
    Some(Linked { markdown, links })
}

/// Whether `event` opens (`start`) or closes an emphasis.
fn is_emphasis(event: &Event<'_>, start: bool) -> bool {
    match event {
        Event::Start(Tag::Emphasis | Tag::Strong) => start,
        Event::End(TagEnd::Emphasis | TagEnd::Strong) => !start,
        _ => false,
    }
}

fn clicks_id() -> egui::Id {
    egui::Id::unique("markdown-render-conversation-clicks")
}

/// Makes the links a viewer draws clickable: those that name a conversation for sure, and a
/// bare uuid only when `known` holds that thread.
pub(super) fn register(
    cache: &mut CommonMarkCache,
    links: &[ConversationLink],
    known: Option<&dyn Fn(&str) -> bool>,
) {
    let Some(known) = known else {
        return;
    };
    for link in links {
        if !link.known_only || known(link.target.id()) {
            cache.add_link_hook(link.destination.clone());
        }
    }
}

/// Hands the clicks the viewer recorded to the shell.
pub(super) fn collect(ctx: &Context, cache: &CommonMarkCache, links: &[ConversationLink]) {
    let clicked: Vec<ConversationTarget> = links
        .iter()
        .filter(|link| cache.get_link_hook(&link.destination) == Some(true))
        .map(|link| link.target.clone())
        .collect();
    if clicked.is_empty() {
        return;
    }
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<Vec<ConversationTarget>>(clicks_id())
            .extend(clicked);
    });
}

/// Presses a conversation link as a click on one in a message would, for the tests of what opens.
#[cfg(test)]
pub fn press_conversation_link(ctx: &Context, target: ConversationTarget) {
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<Vec<ConversationTarget>>(clicks_id())
            .push(target);
    });
}

/// The conversation links pressed since the last call, in drawing order. The shell opens
/// them after the frame, where the selection may change.
pub fn take_conversation_links(ctx: &Context) -> Vec<ConversationTarget> {
    ctx.data_mut(|data| {
        std::mem::take(data.get_temp_mut_or_default::<Vec<ConversationTarget>>(clicks_id()))
    })
}
