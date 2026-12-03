//! What to offer at the cursor of the Config file editor.
//!
//! [`complete`] is a pure function of the document, the cursor and the catalog: a table name in
//! a `[header]`, a key where a line starts, a boolean or enumerated string after `=`. It reads
//! the lexer tokens of the [`Analysis`] and decides from the text before the cursor alone;
//! anything it cannot place (comments, multi-line strings, arrays, inline tables, a line that
//! is not what a setting looks like) offers nothing. Offsets are bytes, as in
//! [`CompletionItem::range`].
use std::ops::Range;

use toml_parser::lexer::{Token, TokenKind};
use toml_parser::{Raw, Span};

use super::catalog::{Catalog, NodeId};
use super::syntax::Analysis;
use crate::composer_input::{CompletionItem, CompletionKind};

/// Candidates beyond this are cut, so the list stays short enough to read.
pub(super) const MAX_ITEMS: usize = 40;

pub(super) struct Completion {
    pub items: Vec<CompletionItem>,
    /// Where the replaced word starts; the same for every item.
    pub anchor: usize,
}

/// The candidates for `cursor` (a byte offset). The word before the cursor must have a
/// character unless `explicit` (Ctrl+Space) asks for everything that fits.
pub(super) fn complete(
    analysis: &Analysis,
    cursor: usize,
    explicit: bool,
    catalog: &Catalog,
) -> Option<Completion> {
    let text = analysis.text();
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let tokens = analysis.tokens();
    let line = Line::scan(text, tokens, cursor)?;
    let items = match line.place()? {
        Place::Header(path) => {
            let node = catalog.descend(catalog.root(), &path)?;
            names(catalog, node, &line, true)?
        }
        Place::Key(path) => {
            let mut full = line.table.clone()?;
            full.extend(path);
            let node = catalog.descend(catalog.root(), &full)?;
            names(catalog, node, &line, false)?
        }
        Place::Value(path) => {
            let mut full = line.table.clone()?;
            full.extend(path);
            let node = catalog.descend(catalog.root(), &full)?;
            values(catalog, node, &line)?
        }
    };
    let items: Vec<CompletionItem> = items.into_iter().take(MAX_ITEMS).collect();
    if (line.prefix().is_empty() && !explicit)
        || items.is_empty()
        || (!explicit && items.iter().all(|item| !item.changes(text)))
    {
        return None;
    }
    let anchor = line.range.start;
    Some(Completion { items, anchor })
}

/// What the cursor sits in.
enum Place {
    /// `[a.b.` — the parent path of the table name being typed.
    Header(Vec<String>),
    /// A key being typed, after the dotted parents typed before it.
    Key(Vec<String>),
    /// The value of this key (relative to the current table).
    Value(Vec<String>),
}

/// The word under the cursor, and the statement it belongs to.
struct Line<'a> {
    text: &'a str,
    /// The table the statement is in: `None` when its header could not be read.
    table: Option<Vec<String>>,
    /// The significant tokens of the statement before the cursor.
    statement: Vec<Token>,
    in_value: bool,
    depth: i32,
    /// The part of the word the replacement covers (empty at the cursor when there is none).
    range: Range<usize>,
    cursor: usize,
    word: Word,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Word {
    None,
    Atom,
    /// A single-line string being typed with this quote.
    Quoted(char),
}

impl<'a> Line<'a> {
    fn scan(text: &'a str, tokens: &[Token], cursor: usize) -> Option<Self> {
        let mut table = Some(Vec::new());
        let mut statement: Vec<Token> = Vec::new();
        let mut in_value = false;
        let mut depth = 0;
        let mut range = cursor..cursor;
        let mut word = Word::None;
        let mut next = None;
        for token in tokens {
            let (start, end) = (token.span().start(), token.span().end());
            if start >= cursor {
                next = Some(*token);
                break;
            }
            let straddles = end > cursor;
            match token.kind() {
                TokenKind::Comment if end >= cursor => return None,
                TokenKind::MlBasicString | TokenKind::MlLiteralString => {
                    if end >= cursor {
                        return None;
                    }
                }
                TokenKind::Atom if end >= cursor => {
                    range = start..end;
                    word = Word::Atom;
                    continue;
                }
                TokenKind::BasicString | TokenKind::LiteralString if end >= cursor => {
                    let quote = text[start..].chars().next()?;
                    let closed = closed_string(&text[start..end]);
                    if closed && !straddles {
                        // The cursor is after a finished string: a value is already there.
                    } else {
                        range = if closed { start..end } else { start..cursor };
                        word = Word::Quoted(quote);
                        continue;
                    }
                }
                _ => {}
            }
            match token.kind() {
                TokenKind::Whitespace | TokenKind::Comment | TokenKind::Eof => {}
                TokenKind::Newline => {
                    if depth <= 0 {
                        if let Some(first) = statement.first()
                            && first.kind() == TokenKind::LeftSquareBracket
                            && !in_value
                        {
                            table = header_path(text, &statement);
                        }
                        statement.clear();
                        in_value = false;
                        depth = 0;
                    }
                }
                kind => {
                    statement.push(*token);
                    if in_value {
                        match kind {
                            TokenKind::LeftSquareBracket | TokenKind::LeftCurlyBracket => {
                                depth += 1;
                            }
                            TokenKind::RightSquareBracket | TokenKind::RightCurlyBracket => {
                                depth -= 1;
                            }
                            _ => {}
                        }
                    } else if kind == TokenKind::Equals {
                        in_value = true;
                    }
                }
            }
        }
        // A word glued to the cursor from the right would be merged with the insertion.
        if word == Word::None
            && let Some(next) = next
            && next.span().start() == cursor
            && matches!(
                next.kind(),
                TokenKind::Atom
                    | TokenKind::BasicString
                    | TokenKind::LiteralString
                    | TokenKind::MlBasicString
                    | TokenKind::MlLiteralString
            )
        {
            return None;
        }
        if depth > 0 {
            return None;
        }
        Some(Self {
            text,
            table,
            statement,
            in_value,
            depth,
            range,
            cursor,
            word,
        })
    }

    /// The typed part of the word, which candidates must start with.
    fn prefix(&self) -> &'a str {
        let start = match self.word {
            Word::None => return "",
            Word::Atom => self.range.start,
            Word::Quoted(quote) => self.range.start + quote.len_utf8(),
        };
        self.text.get(start..self.cursor).unwrap_or("")
    }

    fn place(&self) -> Option<Place> {
        let statement = &self.statement;
        if self.depth > 0 {
            return None;
        }
        if !self.in_value {
            if self.word != Word::Atom && self.word != Word::None {
                return None;
            }
            if statement.first().map(Token::kind) == Some(TokenKind::LeftSquareBracket) {
                let opens = statement
                    .iter()
                    .take_while(|token| token.kind() == TokenKind::LeftSquareBracket)
                    .count();
                if opens > 2 {
                    return None;
                }
                let (parents, trailing) = dotted(self.text, &statement[opens..])?;
                return (parents.is_empty() || trailing).then_some(Place::Header(parents));
            }
            let (parents, trailing) = dotted(self.text, statement)?;
            return (parents.is_empty() || trailing).then_some(Place::Key(parents));
        }
        // Only `key =` may precede the cursor: anything after the `=` is already a value.
        let (equals, key) = statement.split_last()?;
        if equals.kind() != TokenKind::Equals {
            return None;
        }
        let (path, trailing) = dotted(self.text, key)?;
        (!path.is_empty() && !trailing).then_some(Place::Value(path))
    }
}

/// Whether a single-line string token has its closing quote.
fn closed_string(token: &str) -> bool {
    let bytes = token.as_bytes();
    let Some(&quote) = bytes.first() else {
        return false;
    };
    let mut at = 1;
    while at < bytes.len() {
        if quote == b'"' && bytes[at] == b'\\' {
            at += 2;
            continue;
        }
        if bytes[at] == quote {
            return at == bytes.len() - 1;
        }
        at += 1;
    }
    false
}

/// The decoded name of a key token.
fn key_name(text: &str, token: &Token) -> Option<String> {
    if !matches!(
        token.kind(),
        TokenKind::Atom | TokenKind::BasicString | TokenKind::LiteralString
    ) {
        return None;
    }
    let span: Span = token.span();
    let raw = Raw::new_unchecked(
        text.get(span.start()..span.end())?,
        token.kind().encoding(),
        span,
    );
    let mut name = String::new();
    let mut malformed = false;
    raw.decode_key(&mut name, &mut |_: toml_parser::ParseError| {
        malformed = true
    });
    (!malformed).then_some(name)
}

/// `a.b.c` or `a.b.` as names, and whether it ends with the dot.
fn dotted(text: &str, tokens: &[Token]) -> Option<(Vec<String>, bool)> {
    let mut names = Vec::new();
    let mut trailing = false;
    for (index, token) in tokens.iter().enumerate() {
        if index % 2 == 0 {
            names.push(key_name(text, token)?);
            trailing = false;
        } else if token.kind() == TokenKind::Dot {
            trailing = true;
        } else {
            return None;
        }
    }
    Some((names, trailing))
}

/// The table a finished `[a.b]` / `[[a.b]]` statement opens.
fn header_path(text: &str, statement: &[Token]) -> Option<Vec<String>> {
    let opens = statement
        .iter()
        .take_while(|token| token.kind() == TokenKind::LeftSquareBracket)
        .count();
    if opens > 2 {
        return None;
    }
    let close = statement
        .iter()
        .position(|token| token.kind() == TokenKind::RightSquareBracket)?;
    let closes = &statement[close..];
    if closes.len() != opens
        || closes
            .iter()
            .any(|token| token.kind() != TokenKind::RightSquareBracket)
    {
        return None;
    }
    let (path, trailing) = dotted(text, &statement[opens..close])?;
    (!trailing && !path.is_empty()).then_some(path)
}

/// A name written the way a key may be: bare when it can be.
fn key_text(name: &str) -> String {
    let bare = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

fn names(
    catalog: &Catalog,
    node: NodeId,
    line: &Line<'_>,
    tables_only: bool,
) -> Option<Vec<CompletionItem>> {
    let prefix = line.prefix();
    let items: Vec<_> = catalog
        .names(node)
        .into_iter()
        .filter(|(name, table)| name.starts_with(prefix) && (*table || !tables_only))
        .map(|(name, table)| CompletionItem {
            kind: CompletionKind::Setting,
            label: name.to_owned(),
            detail: if table { "table" } else { "key" }.to_owned(),
            range: line.range.clone(),
            replacement: key_text(name),
        })
        .collect();
    (!items.is_empty()).then_some(items)
}

fn values(catalog: &Catalog, node: NodeId, line: &Line<'_>) -> Option<Vec<CompletionItem>> {
    let values = catalog.values(node)?;
    let prefix = line.prefix();
    let quote = match line.word {
        Word::Quoted(quote) => quote,
        _ => '"',
    };
    let mut candidates: Vec<String> = values
        .strings
        .iter()
        .filter(|value| value.starts_with(prefix) && !value.contains(['"', '\'', '\\', '\n']))
        .map(|value| format!("{quote}{value}{quote}"))
        .collect();
    if values.boolean && !matches!(line.word, Word::Quoted(_)) {
        candidates.extend(
            ["true", "false"]
                .into_iter()
                .filter(|value| value.starts_with(prefix))
                .map(str::to_owned),
        );
    }
    let items: Vec<_> = candidates
        .into_iter()
        .map(|replacement| CompletionItem {
            kind: CompletionKind::Setting,
            label: replacement.clone(),
            detail: "value".to_owned(),
            range: line.range.clone(),
            replacement,
        })
        .collect();
    (!items.is_empty()).then_some(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Completes at the `|` in `marked`, which is removed from the text.
    fn at(marked: &str, explicit: bool) -> Option<(String, Completion)> {
        let cursor = marked.find('|').expect("a | marks the cursor");
        let text = marked.replacen('|', "", 1);
        let analysis = Analysis::new(&text);
        complete(&analysis, cursor, explicit, Catalog::bundled()).map(|found| (text, found))
    }

    fn labels(marked: &str, explicit: bool) -> Vec<String> {
        at(marked, explicit)
            .map(|(_, found)| found.items.into_iter().map(|item| item.label).collect())
            .unwrap_or_default()
    }

    /// The text after accepting the first candidate.
    fn accepted(marked: &str) -> String {
        let (mut text, found) = at(marked, false).expect("a candidate");
        let item = &found.items[0];
        text.replace_range(item.range.clone(), &item.replacement);
        text
    }

    #[test]
    fn a_header_prefix_completes_a_table_name() {
        assert_eq!(labels("[diag|", false), ["diagnostics"]);
        assert_eq!(accepted("[diag|"), "[diagnostics");
        assert_eq!(accepted("[diag|]\n"), "[diagnostics]\n");
        assert_eq!(
            labels("[[routing.routes.fast|", false),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_header_offers_tables_only_and_walks_the_path_typed() {
        assert_eq!(labels("[diagnostics.|", true), Vec::<String>::new());
        assert_eq!(labels("[core.re|", false), ["restart"]);
        assert_eq!(labels("[core.restart.|", true), Vec::<String>::new());
        let names = labels("[providers.lab.one.|", true);
        assert!(names.is_empty(), "dots split names: {names:?}");
        let names = labels("[providers.\"lab.one\".|", true);
        assert!(names.contains(&"models".to_owned()), "{names:?}");
        assert!(!names.contains(&"base_url".to_owned()), "{names:?}");
    }

    #[test]
    fn a_key_prefix_completes_inside_the_current_table() {
        assert_eq!(
            labels("[diagnostics]\nlog_|", false),
            ["log_dir", "log_level"]
        );
        assert_eq!(
            accepted("[diagnostics]\nlog_l|"),
            "[diagnostics]\nlog_level"
        );
        assert_eq!(labels("[nope]\nlog_|", false), Vec::<String>::new());
        assert!(labels("dia|", false).contains(&"diagnostics".to_owned()));
    }

    #[test]
    fn keys_of_arbitrary_named_tables_and_array_tables_are_found() {
        let names = labels("[providers.\"lab.one\"]\nbase|", false);
        assert_eq!(names, ["base_url"]);
        assert_eq!(labels("[[routing.routes.fast]]\npro|", false), ["profile"]);
        assert_eq!(
            labels("[[providers.p.models]]\nmetadata_|", false),
            ["metadata_ref", "metadata_source"]
        );
    }

    #[test]
    fn dotted_keys_continue_from_their_parents() {
        assert_eq!(labels("diagnostics.pers|", false), ["persistence"]);
        assert_eq!(labels("[core]\nrestart.time|", false), ["timeout_secs"]);
    }

    #[test]
    fn restart_targets_are_never_offered_but_the_timeout_is() {
        assert_eq!(labels("[core.restart]\nt|", false), ["timeout_secs"]);
        assert!(
            labels("[core.restart]\n|", true)
                .iter()
                .all(|n| n != "targets")
        );
        assert_eq!(
            labels("[core.restart.targets.x]\npa|", false),
            Vec::<String>::new()
        );
    }

    #[test]
    fn values_are_booleans_and_enumerated_strings_only() {
        assert_eq!(
            labels("[diagnostics]\npersistence = |", true),
            ["\"off\"", "\"warnings\"", "\"all\""]
        );
        assert_eq!(
            labels("[diagnostics]\npersistence = wa|", false),
            ["\"warnings\""]
        );
        assert_eq!(
            accepted("[diagnostics]\npersistence = wa|"),
            "[diagnostics]\npersistence = \"warnings\""
        );
        assert_eq!(labels("[metrics]\nenabled = t|", false), ["true"]);
        assert_eq!(labels("[metrics]\nenabled = |", true), ["true", "false"]);
        assert!(labels("[diagnostics]\nlog_level = |", true).is_empty());
        assert!(labels("[[routing.routes.fast]]\nmodel = |", true).is_empty());
    }

    #[test]
    fn a_quoted_value_prefix_completes_inside_its_quotes() {
        assert_eq!(
            accepted("[diagnostics]\npersistence = \"wa|"),
            "[diagnostics]\npersistence = \"warnings\""
        );
        assert_eq!(
            accepted("[diagnostics]\npersistence = \"w|arn\" # c"),
            "[diagnostics]\npersistence = \"warnings\" # c"
        );
        assert_eq!(
            accepted("[diagnostics]\npersistence = 'a|"),
            "[diagnostics]\npersistence = 'all'"
        );
        assert!(labels("[metrics]\nenabled = \"t|", false).is_empty());
    }

    #[test]
    fn existing_punctuation_and_comments_are_left_alone() {
        assert_eq!(
            accepted("[diagnostics]\npersistence = a|  # keep\n"),
            "[diagnostics]\npersistence = \"all\"  # keep\n"
        );
        assert_eq!(accepted("[diag|]  # c\n"), "[diagnostics]  # c\n");
        let (text, found) = at("[diagnostics]\npersistence = |  # keep\n", true).unwrap();
        assert_eq!(found.items[0].range.start, text.find("  # keep").unwrap());
        assert_eq!(found.items[0].range.len(), 0);
    }

    #[test]
    fn nothing_is_offered_where_the_meaning_is_unclear() {
        for marked in [
            "# dia|",
            "[diagnostics] # pers|",
            "p = \"\"\"\npers|\n\"\"\"\n",
            "p = \"\"\"\n|",
            "a = [\n  pers|\n]\n",
            "a = { pers| }",
            "a = [ pers|",
            "x = \"pers|",
            "persistence = \"off\" |",
            "persistence = \"off\"|",
            "[diagnostics]\npersistence = |\"off\"",
            "diagnostics |",
            "[diagnostics] pers|",
            "[[[diag|",
            "diag = 1 pers|",
        ] {
            assert!(
                at(marked, true).is_none(),
                "{marked:?} offered {:?}",
                labels(marked, true)
            );
        }
    }

    #[test]
    fn an_empty_word_needs_the_explicit_request() {
        assert!(at("[diagnostics]\n|", false).is_none());
        assert!(at("[|", false).is_none());
        assert!(at("[|", true).is_some());
        assert!(at("[diagnostics]\n|", true).is_some());
    }

    #[test]
    fn a_word_that_is_already_complete_offers_nothing_unprompted() {
        assert!(at("[diagnostics]\npersistence|", false).is_none());
        assert!(at("[diagnostics]\npersistence|", true).is_some());
    }

    #[test]
    fn offsets_are_bytes_after_non_ascii_text() {
        let (text, found) = at("名前 = \"値\" # 日本語\n[diag|", false).unwrap();
        let item = &found.items[0];
        assert!(text.is_char_boundary(item.range.start));
        assert_eq!(&text[item.range.clone()], "diag");
        assert_eq!(found.anchor, item.range.start);
    }

    #[test]
    fn a_name_that_is_not_a_bare_key_is_quoted() {
        assert_eq!(key_text("log_level"), "log_level");
        assert_eq!(key_text("tool-execution"), "tool-execution");
        assert_eq!(key_text("a.b"), "\"a.b\"");
        assert_eq!(key_text(""), "\"\"");
    }
}
