//! Conversation ids in an assistant message: which ids are found, what a press hands the
//! shell, and what stays as it was (other surfaces, table layout, the viewer's cache).
use std::cell::RefCell;
use std::rc::Rc;

use egui::OutputCommand;
use egui_commonmark::TextPiece;
use egui_kittest::{Harness, kittest::Queryable};

use super::super::conversation_links::{ConversationTarget, linkify, parse_destination};
use super::super::{
    PREPARE_COUNT, Prepared, prepare, render_conversation_markdown, render_markdown,
    take_conversation_links,
};

const RUN: &str = "run-01m8xt9sr12g5cssq9y65dy13c";
const LANE_THREAD: &str = "lane-thread-run-01m8xt9sr12g5cssq9y65dy13c";
const LANE: &str = "lane-run-01m8xt9sr12g5cssq9y65dy13c";
const ESCALATION: &str = "escalation-run-01m8xt9sr12g5cssq9y65dy13c";
const UUID: &str = "0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d";

/// The destinations the text is linked to, in order.
fn found(text: &str) -> Vec<String> {
    linkify(text).map_or_else(Vec::new, |linked| {
        linked
            .links
            .into_iter()
            .map(|link| link.destination)
            .collect()
    })
}

fn thread(id: &str) -> String {
    format!("evorch://thread/{id}")
}

#[test]
fn ids_are_found_as_whole_tokens() {
    let cases: [(String, Vec<String>); 19] = [
        (format!("open {LANE_THREAD}"), vec![thread(LANE_THREAD)]),
        (format!("open {ESCALATION}"), vec![thread(ESCALATION)]),
        (
            format!("open {LANE}"),
            vec![format!("evorch://lane/{LANE}")],
        ),
        (format!("open {RUN}"), vec![format!("evorch://run/{RUN}")]),
        // Japanese text and punctuation next to an id do not hide it.
        (format!("{LANE_THREAD}を開く"), vec![thread(LANE_THREAD)]),
        (format!("（{LANE_THREAD}）。"), vec![thread(LANE_THREAD)]),
        (format!("({LANE_THREAD})."), vec![thread(LANE_THREAD)]),
        (
            format!("{LANE_THREAD}, {RUN}"),
            vec![thread(LANE_THREAD), format!("evorch://run/{RUN}")],
        ),
        (format!("**{LANE_THREAD}**"), vec![thread(LANE_THREAD)]),
        // A multi-byte space before an id is a delimiter, not a boundary inside a character.
        (
            format!("対象：\u{3000}{LANE_THREAD}"),
            vec![thread(LANE_THREAD)],
        ),
        (format!("id\u{a0}{LANE_THREAD}"), vec![thread(LANE_THREAD)]),
        (format!("\u{3000}{UUID}\u{3000}"), vec![thread(UUID)]),
        // The underscores of emphasis are not part of the id.
        (format!("_{LANE_THREAD}_"), vec![thread(LANE_THREAD)]),
        (format!("__{LANE_THREAD}__"), vec![thread(LANE_THREAD)]),
        (
            format!("- id: {ESCALATION}\n- id: {ESCALATION}"),
            vec![thread(ESCALATION)],
        ),
        (format!("`{LANE_THREAD}`"), vec![thread(LANE_THREAD)]),
        (format!("thread {UUID}"), vec![thread(UUID)]),
        (
            format!("thread cli-{UUID}"),
            vec![thread(&format!("cli-{UUID}"))],
        ),
        // Links already in the text are kept; their own text is not linked again.
        (
            format!("[open](evorch://lane/{LANE}) {LANE}"),
            vec![format!("evorch://lane/{LANE}")],
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(found(&text), expected, "{text}");
    }
}

#[test]
fn other_shapes_are_not_ids() {
    let digits = "01m8xt9sr12g5cssq9y65dy13c";
    let texts = [
        "thread-12".to_owned(),
        "thread-0123abcd".to_owned(),
        "run-12".to_owned(),
        "lane-run-12".to_owned(),
        // 25 and 27 digits.
        format!("run-{}", &digits[1..]),
        format!("run-{digits}0"),
        // Not Crockford (`i`, `l`, `o`, `u`), a first digit past 7, upper case.
        "run-01m8xt9sr12g5cssq9y65dy1il".to_owned(),
        "run-81m8xt9sr12g5cssq9y65dy13c".to_owned(),
        RUN.to_uppercase(),
        // Part of a longer identifier or word.
        format!("x{LANE_THREAD}"),
        format!("{LANE_THREAD}x"),
        format!("{LANE_THREAD}-2"),
        format!("foo_{LANE_THREAD}"),
        format!("{LANE_THREAD}_foo"),
        // Uuids of another version, or in upper case.
        "0b1c2d3e-4f50-3a6b-8c7d-9e0f1a2b3c4d".to_owned(),
        UUID.to_uppercase(),
        // Paths, URLs and addresses.
        format!("/tmp/{LANE_THREAD}"),
        format!("src\\{LANE_THREAD}"),
        format!("https://example.com/{LANE_THREAD}"),
        format!("https://example.com/?id={LANE_THREAD}"),
        format!("{LANE_THREAD}.json"),
        format!("{LANE_THREAD}/log"),
        format!("{RUN}@host"),
        format!("see.{RUN}"),
        // Code, existing links and images.
        format!("`ran {LANE_THREAD}`"),
        format!("```\n{LANE_THREAD}\n```"),
        format!("[{LANE_THREAD}](https://example.com)"),
        format!("![{LANE_THREAD}](img.png)"),
        format!("<{LANE_THREAD}>"),
    ];
    for text in texts {
        assert!(found(&text).is_empty(), "{text}");
    }
}

#[test]
fn a_whole_inline_code_id_keeps_its_code_style() {
    let linked = linkify(&format!("see `{LANE_THREAD}`")).unwrap();
    assert_eq!(
        linked.markdown,
        format!("see [`{LANE_THREAD}`]({})", thread(LANE_THREAD))
    );
}

#[test]
fn a_bare_uuid_needs_a_known_thread() {
    let linked = linkify(&format!("{UUID} {LANE_THREAD}")).unwrap();
    let known_only: Vec<_> = linked
        .links
        .iter()
        .map(|link| (link.destination.as_str(), link.known_only))
        .collect();
    assert_eq!(
        known_only,
        [
            (thread(UUID).as_str(), true),
            (thread(LANE_THREAD).as_str(), false)
        ]
    );
    // An explicit link to the same thread no longer depends on the thread list.
    let linked = linkify(&format!("{UUID} [that](evorch://thread/{UUID})")).unwrap();
    assert_eq!(linked.links.len(), 1);
    assert!(!linked.links[0].known_only);
}

#[test]
fn explicit_links_are_parsed_exactly() {
    for (destination, target) in [
        (
            "evorch://lane/lane-run-x",
            ConversationTarget::Lane("lane-run-x".into()),
        ),
        (
            "evorch://thread/cli-a.b",
            ConversationTarget::Thread("cli-a.b".into()),
        ),
        (
            "evorch://run/run-12",
            ConversationTarget::Run("run-12".into()),
        ),
    ] {
        assert_eq!(
            parse_destination(destination),
            Some(target),
            "{destination}"
        );
    }
    let long = format!("evorch://thread/{}", "a".repeat(129));
    for destination in [
        "evorch://thread/",
        "evorch://thread",
        "evorch://thread/a/b",
        "evorch://thread/a?x=1",
        "evorch://thread/a#top",
        "evorch://thread/a%20b",
        "evorch://thread/.",
        "evorch://thread/..",
        "evorch://thread/a b",
        "evorch://thread/日本",
        "evorch://other/a",
        "evorch://Thread/a",
        "EVORCH://thread/a",
        "evorch:thread/a",
        "evorch:///thread/a",
        "https://thread/a",
        long.as_str(),
    ] {
        assert_eq!(parse_destination(destination), None, "{destination}");
        assert!(
            found(&format!("[x]({destination})")).is_empty(),
            "{destination}"
        );
    }
}

type Pressed = Rc<RefCell<Vec<ConversationTarget>>>;

/// Draws `source` as an assistant message (`known` says which threads the client holds) and
/// records what is pressed, the way the shell takes it after each frame.
fn assistant(
    source: &str,
    known: &'static [&'static str],
    width: f32,
) -> (Harness<'static>, Pressed) {
    let pressed = Pressed::default();
    let sink = Rc::clone(&pressed);
    let source = source.to_owned();
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(width + 40.0, 600.0))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            ui.set_width(width);
            render_conversation_markdown(ui, &source, "assistant", None, None, &|id| {
                known.contains(&id)
            });
            sink.borrow_mut().extend(take_conversation_links(ui.ctx()));
        });
    harness.run_steps(2);
    (harness, pressed)
}

fn open_urls(harness: &Harness<'_>) -> usize {
    harness
        .output()
        .platform_output
        .commands
        .iter()
        .filter(|command| matches!(command, OutputCommand::OpenUrl(_)))
        .count()
}

#[test]
fn pressing_an_id_hands_its_target_over_without_opening_a_url() {
    let source =
        format!("Lane {LANE_THREAD} reports run {RUN}, see [the lane](evorch://lane/{LANE}).");
    let (mut harness, pressed) = assistant(&source, &[], 500.0);
    for (label, target) in [
        (LANE_THREAD, ConversationTarget::Thread(LANE_THREAD.into())),
        (RUN, ConversationTarget::Run(RUN.into())),
        ("the lane", ConversationTarget::Lane(LANE.into())),
    ] {
        pressed.borrow_mut().clear();
        harness.get_by_label(label).click();
        harness.run();
        assert_eq!(*pressed.borrow(), [target], "{label}");
    }
    assert_eq!(open_urls(&harness), 0);
}

#[test]
fn an_id_alone_in_inline_code_is_pressable() {
    let (mut harness, pressed) = assistant(&format!("see `{ESCALATION}`"), &[], 500.0);
    harness.get_by_label(ESCALATION).click();
    harness.run();
    assert_eq!(
        *pressed.borrow(),
        [ConversationTarget::Thread(ESCALATION.into())]
    );
}

#[test]
fn ids_in_a_table_cell_are_pressable() {
    let source = format!(
        "| Lane | Notes |\n|---|---|\n| {LANE_THREAD} | done |\n| [go](evorch://run/{RUN}) | open |\n"
    );
    let (mut harness, pressed) = assistant(&source, &[], 500.0);
    harness.get_by_label(LANE_THREAD).click();
    harness.run();
    assert_eq!(
        *pressed.borrow(),
        [ConversationTarget::Thread(LANE_THREAD.into())]
    );
    pressed.borrow_mut().clear();
    harness.get_by_label("go").click();
    harness.run();
    assert_eq!(*pressed.borrow(), [ConversationTarget::Run(RUN.into())]);
    assert_eq!(open_urls(&harness), 0);
}

static HELD: [&str; 1] = [UUID];

#[test]
fn a_bare_uuid_is_pressable_only_while_the_thread_is_held() {
    let source = format!("thread {UUID}");
    let (mut harness, pressed) = assistant(&source, &HELD, 500.0);
    harness.get_by_label(UUID).click();
    harness.run();
    assert_eq!(*pressed.borrow(), [ConversationTarget::Thread(UUID.into())]);

    let (mut harness, pressed) = assistant(&source, &[], 500.0);
    harness.get_by_label(UUID).click();
    harness.run();
    assert!(pressed.borrow().is_empty());
    assert_eq!(open_urls(&harness), 0);
}

#[test]
fn an_unknown_internal_link_is_neither_pressable_nor_opened() {
    let source = "[a](evorch://thread/a/b) [b](evorch://other/x) [c](evorch://thread/..)";
    let (mut harness, pressed) = assistant(source, &[], 500.0);
    for label in ["a", "b", "c"] {
        harness.get_by_label(label).click();
        harness.run();
    }
    assert!(pressed.borrow().is_empty());
    assert_eq!(open_urls(&harness), 0);
}

#[test]
fn other_surfaces_draw_the_same_text_without_links() {
    // Given: the same text drawn as a message and as a file preview, alternately.
    let source = format!("see {LANE_THREAD}");
    let pressed = Pressed::default();
    let sink = Rc::clone(&pressed);
    let text = source.clone();
    let before = PREPARE_COUNT.with(std::cell::Cell::get);
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(500.0, 400.0))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            render_conversation_markdown(ui, &text, "message", None, None, &|_| false);
            render_markdown(ui, &text, "preview");
            sink.borrow_mut().extend(take_conversation_links(ui.ctx()));
        });
    harness.run_steps(3);
    // Then: each mode was prepared once, and only the message is pressable.
    assert_eq!(PREPARE_COUNT.with(std::cell::Cell::get) - before, 2);
    // The preview draws the sentence as one plain label; only the message splits the id out.
    assert_eq!(harness.get_all_by_label(LANE_THREAD).count(), 1);
    harness.get_by_label(&source);
    for node in harness.get_all_by_label(LANE_THREAD) {
        node.click();
    }
    harness.run();
    assert_eq!(pressed.borrow().len(), 1);
    assert_eq!(open_urls(&harness), 0);
}

#[test]
fn preparing_links_is_counted_in_the_cache_bytes() {
    let source = format!("{LANE_THREAD} and\n\n| a |\n|---|\n| {RUN} |\n");
    let bytes = |links| {
        let prepared: Prepared = prepare(&source, None, links);
        prepared.bytes()
    };
    assert!(bytes(true) > bytes(false) + LANE_THREAD.len());
}

/// What a table drew: the left edge of each header and the width of the whole.
fn table_layout(source: &str, assistant_mode: bool) -> (Vec<f32>, f32) {
    let width = Rc::new(std::cell::Cell::new(0.0_f32));
    let measured = Rc::clone(&width);
    let source = source.to_owned();
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(420.0, 400.0))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            ui.set_width(380.0);
            if assistant_mode {
                render_conversation_markdown(ui, &source, "table", None, None, &|_| false);
            } else {
                render_markdown(ui, &source, "table");
            }
            measured.set(ui.min_rect().width());
        });
    harness.run_steps(3);
    let lefts = ["Lane", "Summary", "State"]
        .map(|header| harness.get_by_label(header).rect().left())
        .to_vec();
    (lefts, width.get())
}

#[test]
fn linking_an_id_in_a_table_leaves_every_column_width_alone() {
    // Given: a table too wide for the message whose first column holds a lane thread id.
    let source = format!(
        "| Lane | Summary | State |\n|---|---|---|\n| {LANE_THREAD} | a fairly long summary of what happened in the lane | done |\n"
    );
    // When: it is drawn as a message and as a plain document.
    let (assistant_lefts, assistant_total) = table_layout(&source, true);
    let (plain_lefts, plain_total) = table_layout(&source, false);
    // Then: each column starts where it did, so every width but the last is unchanged, and
    // the whole is as wide as before, so the last is too.
    assert_eq!(assistant_lefts, plain_lefts);
    assert_eq!(assistant_total, plain_total);
    // The link syntax is not in the cell sources the widths are taken from.
    let linked = prepare(&source, None, true);
    let plain = prepare(&source, None, false);
    let cells = |prepared: &Prepared| {
        prepared
            .blocks
            .iter()
            .filter_map(|(_, block)| match block {
                super::super::Block::Table(table) => {
                    Some((table.header.clone(), table.rows.clone()))
                }
                super::super::Block::Code(_) => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(cells(&linked), cells(&plain));
}

#[test]
fn a_search_hit_on_an_id_is_painted() {
    // Given: a hook that marks every piece of text the viewer offers.
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(500.0, 200.0))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            let marks = |piece: TextPiece<'_>| match piece {
                TextPiece::Text(text) => vec![egui_commonmark::TextMark {
                    range: 0..text.len(),
                    fill: egui::Color32::from_rgb(200, 30, 30),
                    color: None,
                    reveal: false,
                }],
                _ => Vec::new(),
            };
            render_conversation_markdown(
                ui,
                &format!("see {LANE_THREAD} now"),
                "marks",
                None,
                Some(&marks),
                &|_| false,
            );
        });
    harness.run_steps(2);
    // Then: the id, drawn as a link, is painted with the hit background like the prose.
    let mut painted = Vec::new();
    for clipped in &harness.output().shapes {
        if let egui::epaint::Shape::Text(text) = &clipped.shape {
            for section in &text.galley.job.sections {
                if section.format.background != egui::Color32::TRANSPARENT {
                    let range =
                        usize::from(section.byte_range.start)..usize::from(section.byte_range.end);
                    painted.push(text.galley.job.text[range].to_owned());
                }
            }
        }
    }
    assert!(
        painted.iter().any(|text| text == LANE_THREAD),
        "{painted:?}"
    );
}
