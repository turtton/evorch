//! The TOML the Config file editor shows: what each part of the text is, found with the
//! error-recovering lexer and event parser of `toml_parser`.
//!
//! The text is the draft as it is typed, so it is often not valid TOML. Whatever the parser
//! cannot place stays in the plain colour, and the colours never change the text: the
//! sections of [`layout_job`] always join up to exactly the draft.
use std::ops::Range;

use egui::text::{ByteIndex, LayoutJob, LayoutSection, TextFormat};
use toml_parser::Source;
use toml_parser::lexer::Token;
use toml_parser::parser::{Event, EventKind, RecursionGuard, parse_document};

use crate::theme::tokens::palette;

/// How deep arrays and inline tables may nest before the parser stops descending.
const MAX_NESTING: u32 = 32;

/// The parts of a document that get their own colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Comment,
    /// A `[table]` / `[[array.table]]` header, brackets and names.
    Table,
    Key,
    String,
    Number,
    Bool,
}

impl Kind {
    #[cfg(test)]
    pub(super) const ALL: [Self; 6] = [
        Self::Comment,
        Self::Table,
        Self::Key,
        Self::String,
        Self::Number,
        Self::Bool,
    ];

    /// The colour of this kind in the installed palette.
    pub(super) fn color(self) -> egui::Color32 {
        let palette = palette();
        match self {
            Self::Comment => palette.TEXT_MUTED,
            Self::Table => palette.MERGED_FG,
            Self::Key => palette.INFO,
            Self::String => palette.SUCCESS,
            Self::Number => palette.WARNING_FG,
            Self::Bool => palette.QUESTION_FG,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Highlight {
    pub range: Range<usize>,
    pub kind: Kind,
}

/// One parse of one text: its tokens (the completion reads them) and its coloured ranges.
pub(super) struct Analysis {
    text: String,
    tokens: Vec<Token>,
    highlights: Vec<Highlight>,
}

impl Analysis {
    pub(super) fn new(text: &str) -> Self {
        let tokens = Source::new(text).lex().into_vec();
        let mut events: Vec<Event> = Vec::new();
        {
            let mut guard = RecursionGuard::new(&mut events, MAX_NESTING);
            parse_document(&tokens, &mut guard, &mut |_error| {});
        }
        Self {
            highlights: highlights(text, &events),
            tokens,
            text: text.to_owned(),
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn tokens(&self) -> &[Token] {
        &self.tokens
    }

    pub(super) fn highlights(&self) -> &[Highlight] {
        &self.highlights
    }
}

/// Turns parser events into ordered, non-overlapping ranges on character boundaries.
fn highlights(text: &str, events: &[Event]) -> Vec<Highlight> {
    let mut found: Vec<Highlight> = Vec::new();
    let mut header = false;
    let mut push = |range: Range<usize>, kind: Kind| {
        let after_last = found
            .last()
            .is_none_or(|last| last.range.end <= range.start);
        if range.start < range.end
            && range.end <= text.len()
            && text.is_char_boundary(range.start)
            && text.is_char_boundary(range.end)
            && after_last
        {
            found.push(Highlight { range, kind });
        }
    };
    for event in events {
        let span = event.span();
        let range = span.start()..span.end();
        match event.kind() {
            EventKind::StdTableOpen | EventKind::ArrayTableOpen => {
                header = true;
                push(range, Kind::Table);
            }
            EventKind::StdTableClose | EventKind::ArrayTableClose => {
                header = false;
                push(range, Kind::Table);
            }
            EventKind::SimpleKey => {
                push(range, if header { Kind::Table } else { Kind::Key });
            }
            EventKind::KeySep if header => push(range, Kind::Table),
            EventKind::Scalar => {
                let kind = if event.encoding().is_some() {
                    Kind::String
                } else if matches!(text.get(range.clone()), Some("true" | "false")) {
                    Kind::Bool
                } else {
                    Kind::Number
                };
                push(range, kind);
            }
            EventKind::Comment => push(range, Kind::Comment),
            EventKind::Newline => header = false,
            _ => {}
        }
    }
    found
}

/// The editor's text as sections that cover it exactly, coloured by `highlights`.
pub(super) fn layout_job(
    text: &str,
    highlights: &[Highlight],
    (font, line_height): (egui::FontId, f32),
    plain: egui::Color32,
    wrap_width: f32,
) -> LayoutJob {
    let format = |color: egui::Color32| TextFormat {
        font_id: font.clone(),
        color,
        line_height: Some(line_height),
        ..TextFormat::default()
    };
    let mut job = LayoutJob {
        text: text.to_owned(),
        wrap: egui::text::TextWrapping {
            max_width: wrap_width,
            ..Default::default()
        },
        break_on_newline: true,
        halign: egui::Align::LEFT,
        keep_trailing_whitespace: true,
        ..Default::default()
    };
    let mut at = 0;
    let mut sections = Vec::with_capacity(highlights.len() * 2 + 1);
    let mut section = |range: Range<usize>, color: egui::Color32| {
        if range.start < range.end {
            sections.push(LayoutSection {
                leading_space: 0.0,
                wrap_indent: 0.0,
                byte_range: ByteIndex(range.start)..ByteIndex(range.end),
                format: format(color),
            });
        }
    };
    for highlight in highlights {
        section(at..highlight.range.start, plain);
        section(highlight.range.clone(), highlight.kind.color());
        at = highlight.range.end;
    }
    section(at..text.len(), plain);
    if sections.is_empty() {
        sections.push(LayoutSection {
            leading_space: 0.0,
            wrap_indent: 0.0,
            byte_range: ByteIndex(0)..ByteIndex(0),
            format: format(plain),
        });
    }
    job.sections = sections;
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kind and the text of each coloured range.
    fn painted(text: &str) -> Vec<(Kind, String)> {
        Analysis::new(text)
            .highlights()
            .iter()
            .map(|highlight| (highlight.kind, text[highlight.range.clone()].to_owned()))
            .collect()
    }

    fn expect(found: Vec<(Kind, String)>, wanted: &[(Kind, &str)]) {
        let wanted: Vec<_> = wanted
            .iter()
            .map(|(kind, text)| (*kind, (*text).to_owned()))
            .collect();
        assert_eq!(found, wanted);
    }

    fn assert_covers(text: &str) {
        let analysis = Analysis::new(text);
        let job = layout_job(
            text,
            analysis.highlights(),
            (egui::FontId::monospace(12.0), 14.0),
            egui::Color32::WHITE,
            400.0,
        );
        let joined: String = job
            .sections
            .iter()
            .map(|section| &text[section.byte_range.start.0..section.byte_range.end.0])
            .collect();
        assert_eq!(joined, text, "the sections must rebuild the draft exactly");
        assert_eq!(job.text, text);
        for pair in job.sections.windows(2) {
            assert_eq!(pair[0].byte_range.end, pair[1].byte_range.start);
        }
    }

    #[test]
    fn a_document_is_coloured_by_kind() {
        let text = "# top\nversion = 3\n[diagnostics]\npersistence = \"all\"\nenabled = true\n";
        expect(
            painted(text),
            &[
                (Kind::Comment, "# top"),
                (Kind::Key, "version"),
                (Kind::Number, "3"),
                (Kind::Table, "["),
                (Kind::Table, "diagnostics"),
                (Kind::Table, "]"),
                (Kind::Key, "persistence"),
                (Kind::String, "\"all\""),
                (Kind::Key, "enabled"),
                (Kind::Bool, "true"),
            ],
        );
        assert_covers(text);
    }

    #[test]
    fn strings_and_booleans_are_told_apart_from_numbers_and_words() {
        expect(
            painted("a = \"42\"\nb = 42\nc = \"true\"\nd = false\ne = 1.5\n"),
            &[
                (Kind::Key, "a"),
                (Kind::String, "\"42\""),
                (Kind::Key, "b"),
                (Kind::Number, "42"),
                (Kind::Key, "c"),
                (Kind::String, "\"true\""),
                (Kind::Key, "d"),
                (Kind::Bool, "false"),
                (Kind::Key, "e"),
                (Kind::Number, "1.5"),
            ],
        );
    }

    #[test]
    fn a_hash_inside_a_string_is_not_a_comment() {
        expect(
            painted("url = \"http://x/#frag\" # real\n"),
            &[
                (Kind::Key, "url"),
                (Kind::String, "\"http://x/#frag\""),
                (Kind::Comment, "# real"),
            ],
        );
    }

    #[test]
    fn array_tables_dotted_keys_and_inline_tables_are_understood() {
        expect(
            painted("[[routing.routes.fast]]\nprofile = \"a\"\nx.y = { z = 1 }\n"),
            &[
                (Kind::Table, "[["),
                (Kind::Table, "routing"),
                (Kind::Table, "."),
                (Kind::Table, "routes"),
                (Kind::Table, "."),
                (Kind::Table, "fast"),
                (Kind::Table, "]]"),
                (Kind::Key, "profile"),
                (Kind::String, "\"a\""),
                (Kind::Key, "x"),
                (Kind::Key, "y"),
                (Kind::Key, "z"),
                (Kind::Number, "1"),
            ],
        );
    }

    #[test]
    fn multi_line_strings_are_one_string() {
        let text = "p = \"\"\"\nline # not a comment\n[not.a.table]\n\"\"\"\nq = 1\n";
        let found = painted(text);
        assert_eq!(found[0], (Kind::Key, "p".to_owned()));
        assert_eq!(found[1].0, Kind::String);
        assert!(found[1].1.contains("[not.a.table]"));
        assert_eq!(found[2], (Kind::Key, "q".to_owned()));
        assert_eq!(found.len(), 4);
    }

    #[test]
    fn unfinished_text_still_covers_the_draft_without_panicking() {
        for text in [
            "",
            "[diag",
            "[[",
            "log_",
            "a = ",
            "a = \"open",
            "a = [1, 2",
            "a = { b = ",
            "= = =",
            "\u{feff}a = 1",
            "名前 = \"値\" # 日本語\n[表.キー]\n",
            "[a]\r\nb = 'c'\r\n",
            "a = \"\"\"never closed",
        ] {
            assert_covers(text);
        }
        assert_eq!(painted("[diag")[0], (Kind::Table, "[".to_owned()));
    }

    #[test]
    fn deep_nesting_is_cut_off_but_the_draft_is_still_covered() {
        let text = format!("a = {}1{}\n", "[".repeat(300), "]".repeat(300));
        assert_covers(&text);
    }

    #[test]
    fn every_kind_has_its_own_colour_in_both_palettes() {
        use crate::theme::tokens::{Palette, install_palette};
        for palette in [Palette::tokyo_night(), Palette::graphite()] {
            install_palette(palette);
            let mut colors: Vec<_> = Kind::ALL.iter().map(|kind| kind.color()).collect();
            colors.push(palette.TEXT);
            let count = colors.len();
            colors.sort_by_key(|color| color.to_array());
            colors.dedup();
            assert_eq!(colors.len(), count, "kinds and plain text must be distinct");
        }
    }
}
