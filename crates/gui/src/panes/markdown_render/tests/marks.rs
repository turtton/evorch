//! The text a message is drawn as is offered, piece by piece, to the hook that marks search
//! hits, and what it marks is painted with a background.
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use egui::Color32;
use egui_commonmark::{TextMark, TextPiece};

use super::*;
use crate::panes::markdown_render::render_markdown_in_workspace_marked;

/// Marks the chars `ranges` name of the text the pieces add up to (a break counts one char, as
/// the find bar counts it), and records the pieces.
#[derive(Default)]
struct Probe {
    ranges: Vec<Range<usize>>,
    at: Cell<usize>,
    pieces: RefCell<Vec<String>>,
    display: RefCell<String>,
}

impl Probe {
    fn marks(&self, piece: TextPiece<'_>) -> Vec<TextMark> {
        let (text, label) = match piece {
            TextPiece::Text(text) => (text, format!("text:{text}")),
            TextPiece::Space => (" ", "space".to_owned()),
            TextPiece::Break => ("\n", "break".to_owned()),
        };
        self.pieces.borrow_mut().push(label);
        self.display.borrow_mut().push_str(text);
        let start = self.at.get();
        let end = start + text.chars().count();
        self.at.set(end);
        let byte = |chars: usize| {
            text.char_indices()
                .nth(chars)
                .map_or(text.len(), |(at, _)| at)
        };
        self.ranges
            .iter()
            .enumerate()
            .filter(|(_, range)| range.start < end && range.end > start)
            .map(|(which, range)| TextMark {
                range: byte(range.start.max(start) - start)..byte(range.end.min(end) - start),
                fill: if which == 0 { RED } else { BLUE },
                color: None,
                reveal: false,
            })
            .collect()
    }
}

const RED: Color32 = Color32::from_rgb(200, 30, 30);
const BLUE: Color32 = Color32::from_rgb(30, 30, 200);

fn drawn(source: &str, ranges: Vec<Range<usize>>) -> (Harness<'static>, Rc<Probe>) {
    let probe = Rc::new(Probe {
        ranges,
        ..Probe::default()
    });
    let source = source.to_owned();
    let hook = Rc::clone(&probe);
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(600.0, 800.0))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            probe_reset(&hook);
            let marks = |piece: TextPiece<'_>| hook.marks(piece);
            render_markdown_in_workspace_marked(ui, &source, "marks", None, Some(&marks));
        });
    harness.run_steps(2);
    (harness, probe)
}

/// A frame draws the message again from its first piece.
fn probe_reset(probe: &Probe) {
    probe.at.set(0);
    probe.pieces.borrow_mut().clear();
    probe.display.borrow_mut().clear();
}

/// [`drawn`] with the first occurrence of each of `needles` in the text drawn marked.
fn drawn_marking(source: &str, needles: &[&str]) -> (Harness<'static>, Rc<Probe>) {
    let (_, plain) = drawn(source, vec![]);
    let display = plain.display.borrow().clone();
    let ranges = needles
        .iter()
        .map(|needle| {
            let at = display.find(needle).expect("the text is drawn");
            let start = display[..at].chars().count();
            start..start + needle.chars().count()
        })
        .collect();
    drawn(source, ranges)
}

/// What the last frame painted with a background: the text and the color.
fn painted(harness: &Harness<'_>) -> Vec<(String, Color32)> {
    fn collect(shape: &Shape, out: &mut Vec<(String, Color32)>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, out)),
            Shape::Text(text) => {
                let job = &text.galley.job;
                for section in &job.sections {
                    if section.format.background != Color32::TRANSPARENT {
                        let range = usize::from(section.byte_range.start)
                            ..usize::from(section.byte_range.end);
                        out.push((job.text[range].to_owned(), section.format.background));
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &harness.output().shapes {
        collect(&clipped.shape, &mut out);
    }
    out
}

fn pieces(probe: &Probe) -> Vec<String> {
    probe.pieces.borrow().clone()
}

// Given: "bold" laid out as "bo" in bold and "ld" in plain text, and a hit over all of it
// Then: the viewer offers the pieces in one run, and paints the hit on both sides of the style
//       boundary
#[test]
fn a_hit_across_a_style_boundary_is_painted_on_both_sides() {
    let (harness, probe) = drawn_marking("see **bo**ld text", &["bold"]);
    assert_eq!(
        pieces(&probe)
            .iter()
            .filter(|p| p.starts_with("text:"))
            .collect::<Vec<_>>(),
        ["text:see ", "text:bo", "text:ld text"]
    );
    assert_eq!(painted(&harness), [("bo".into(), RED), ("ld".into(), RED)]);
}

// Given: a link and an inline code span, each hit inside
// Then: both are painted, the code in monospace without its own background in the hit's place
#[test]
fn hits_in_links_and_code_spans_are_painted() {
    let (harness, _) = drawn_marking(
        "a [link text](https://example.com) and `code`",
        &["nk te", "code"],
    );
    assert_eq!(
        painted(&harness),
        [("nk te".into(), RED), ("code".into(), BLUE)]
    );
}

// Given: a fenced code block and a hit on one char of it
// Then: the block is offered as one piece without its closing newline, and the hit is painted
#[test]
fn a_hit_in_a_code_block_is_painted() {
    let (harness, probe) = drawn_marking("```\nlet x = 1;\n```", &["x"]);
    assert!(
        pieces(&probe).contains(&"text:let x = 1;".to_owned()),
        "{:?}",
        pieces(&probe)
    );
    assert_eq!(painted(&harness), [("x".into(), RED)]);
}

// Given: two paragraphs, a soft line break, a hard break, an image and a table
// Then: blocks and hard breaks end a run, a soft break is a space, an image's alt text is not
//       text on screen and is not offered, and table cells come in reading order
#[test]
fn breaks_images_and_table_cells_are_offered_as_drawn() {
    let (_, probe) = drawn(
        "one\ntwo\n\nthree  \nfour\n\n![alt text](missing.png)",
        vec![],
    );
    let all = pieces(&probe);
    let at = |piece: &str| all.iter().position(|p| p == piece).unwrap();
    assert!(all.contains(&"space".to_owned()));
    assert!(at("text:one") < at("text:two") && at("text:two") < at("text:three"));
    assert!(
        all[at("text:two")..at("text:three")].contains(&"break".to_owned()),
        "{all:?}"
    );
    assert!(
        all[at("text:three")..at("text:four")].contains(&"break".to_owned()),
        "a hard break ends the run: {all:?}"
    );
    assert!(
        !all.iter().any(|piece| piece.contains("alt text")),
        "{all:?}"
    );

    let (_, table) = drawn("| a | b |\n|---|---|\n| c | d |\n", vec![]);
    let cells: Vec<_> = pieces(&table)
        .into_iter()
        .filter(|piece| piece.starts_with("text:"))
        .collect();
    assert_eq!(cells, ["text:a", "text:b", "text:c", "text:d"]);
}

// Given: a hook that marks nothing
// Then: the message is laid out exactly as without a hook
#[test]
fn a_hook_that_marks_nothing_leaves_the_layout_alone() {
    let source =
        "# Title\n\nsome **bold** and `code`, a [link](https://example.com).\n\n- one\n- two\n";
    let (marked, _) = drawn(source, vec![]);
    let mut plain = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(600.0, 800.0))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            render_markdown(ui, source, "marks");
        });
    plain.run_steps(2);
    let texts = |harness: &Harness<'_>| {
        let mut out = Vec::new();
        for clipped in &harness.output().shapes {
            if let Shape::Text(text) = &clipped.shape {
                out.push((text.galley.text().to_owned(), text.pos));
            }
        }
        out
    };
    assert_eq!(texts(&marked), texts(&plain));
}
