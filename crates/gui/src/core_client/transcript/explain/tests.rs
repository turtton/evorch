//! The selection of a committed reply, quoted as the screen shows it, driven by real pointer
//! and key input on a plain egui `Context`: no AccessKit tree, no clipboard read.
use super::super::{
    Scope, TranscriptView,
    tests::{committed, history},
    transcript,
};
use super::*;
use crate::core_client::cache::Cache;
use egui::{Event, Galley, Key, Modifiers, OutputCommand, PointerButton, RawInput, Shape, Vec2};
use std::sync::Arc;
use workbench_protocol::ids::ThreadId;

struct Driver {
    ctx: Context,
    cache: Cache,
    thread: ThreadId,
    width: f32,
    height: f32,
    time: f64,
    out: egui::FullOutput,
    /// What the button handed over when it was clicked in the last frame.
    clicked: Option<String>,
    input_rect: Rect,
    draft: String,
    layer_shift: Option<egui::emath::TSTransform>,
    enabled: bool,
}

impl Driver {
    fn new(markdown: &str, width: f32) -> Self {
        Self::rows(vec![committed("r", 0, "assistant", markdown)], width)
    }

    fn rows(rows: Vec<CommittedMessage>, width: f32) -> Self {
        let mut driver = Self {
            ctx: Context::default(),
            cache: history(rows),
            thread: ThreadId::new("thr").unwrap(),
            width,
            height: 540.,
            time: 0.,
            out: Default::default(),
            clicked: None,
            input_rect: Rect::NOTHING,
            draft: "draft-input".into(),
            layer_shift: None,
            enabled: true,
        };
        crate::theme::install(&driver.ctx);
        driver.step(vec![]);
        driver.step(vec![]);
        driver
    }

    fn step(&mut self, events: Vec<Event>) {
        self.input(events, Modifiers::NONE);
    }

    fn input(&mut self, events: Vec<Event>, modifiers: Modifiers) {
        self.time += 0.04;
        let events = std::iter::once(Event::ModifiersChanged(modifiers))
            .chain(events)
            .collect();
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(self.width, self.height),
            )),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let mut clicked = None;
        self.out = self.ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                if let Some(tx) = self.layer_shift {
                    ui.ctx().set_transform_layer(ui.layer_id(), tx);
                }
                self.input_rect = ui.text_edit_singleline(&mut self.draft).rect;
                begin(ui.ctx());
                transcript(
                    ui,
                    &mut Default::default(),
                    TranscriptView {
                        cache: &self.cache,
                        scope: Scope::Thread(&self.thread),
                        base: None,
                        chips: None,
                        branch: None,
                        find: None,
                        inline: None,
                    },
                    |_| {},
                    |_, _| {},
                    &mut vec![],
                );
                clicked = finish(ui, &self.thread, self.enabled);
            });
        });
        self.out.textures_delta.clear();
        assert!(
            self.out.platform_output.accesskit_update.is_none(),
            "the selection is read without the accessibility tree"
        );
        self.clicked = clicked;
    }

    /// The quote the button is offered for.
    fn quote(&self) -> Option<Quote> {
        self.shown().map(|shown| shown.quote)
    }

    fn shown(&self) -> Option<Shown> {
        self.ctx
            .data(|d| d.get_temp::<Shown>(shown_slot()))
            .filter(|shown| shown.thread == self.thread)
    }

    fn button(pos: Pos2, pressed: bool, modifiers: Modifiers) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers,
        }
    }

    fn click(&mut self, pos: Pos2, modifiers: Modifiers) {
        self.input(vec![Event::PointerMoved(pos)], modifiers);
        self.input(vec![Self::button(pos, true, modifiers)], modifiers);
        self.input(vec![Self::button(pos, false, modifiers)], modifiers);
    }

    fn drag(&mut self, a: Pos2, b: Pos2) {
        self.step(vec![Event::PointerMoved(a)]);
        self.step(vec![Self::button(a, true, Modifiers::NONE)]);
        self.step(vec![Event::PointerMoved(b)]);
        self.step(vec![Self::button(b, false, Modifiers::NONE)]);
        self.step(vec![]);
    }

    /// What egui itself copies of the same selection.
    fn copies(&mut self) -> Vec<String> {
        self.step(vec![Event::Copy]);
        self.out
            .platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        self.input(
            vec![Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            modifiers,
        );
    }

    /// The `nth` text on screen that reads `text`, as painted.
    fn painted(&self, nth: usize, text: &str) -> (Pos2, Arc<Galley>) {
        self.out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                Shape::Text(t) if t.galley.text() == text => Some((t.pos, t.galley.clone())),
                _ => None,
            })
            .nth(nth)
            .unwrap_or_else(|| {
                panic!(
                    "no text {text:?} among {:?}",
                    self.out
                        .shapes
                        .iter()
                        .filter_map(|s| match &s.shape {
                            Shape::Text(t) => Some(t.galley.text().to_owned()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                )
            })
    }

    /// Where the character `at` of the `nth` text `text` is, a little inside the text so
    /// that a point at its end is still over it.
    fn point(&self, nth: usize, text: &str, at: usize) -> Pos2 {
        let (pos, galley) = self.painted(nth, text);
        let cursor = galley.pos_from_cursor(cursor(at)).center();
        let size = galley.size();
        pos + vec2(
            cursor.x.clamp(0.25, size.x - 0.25),
            cursor.y.clamp(0.25, size.y - 0.25),
        )
    }

    /// The bottom of the row `at` is on, at `at`.
    fn row_end(&self, nth: usize, text: &str, at: usize) -> Pos2 {
        let (pos, galley) = self.painted(nth, text);
        pos + galley.pos_from_cursor(cursor(at)).left_bottom().to_vec2()
    }

    fn select(&mut self, a: (&str, usize), b: (&str, usize)) {
        let (a, b) = (self.point(0, a.0, a.1), self.point(0, b.0, b.1));
        self.drag(a, b);
    }

    /// The quote is `text`, ends at `end` and is what egui copies too.
    fn expect(&mut self, text: &str, end: (usize, &str, usize)) {
        let quote = self.quote().unwrap_or_else(|| {
            panic!(
                "no quote (expected {text:?}); native Copy = {:?}",
                self.copies()
            )
        });
        assert_eq!(quote.text, text);
        let want = self.row_end(end.0, end.1, end.2);
        assert!(
            quote.end.distance(want) < 0.6,
            "end {:?}, expected {want:?}",
            quote.end
        );
        assert_eq!(self.copies(), [text]);
    }
}

fn cursor(index: usize) -> CCursor {
    CCursor {
        index: egui::text::CharIndex(index),
        prefer_next_row: true,
    }
}

#[test]
fn wrapped_japanese_is_quoted_by_characters_and_ends_where_the_highlight_ends() {
    let text = "日本語の折り返しを確認するための長い文章です。さらに長い文章を続けます。";
    let mut d = Driver::new(text, 164.);
    assert!(d.painted(0, text).1.rows.len() >= 2);
    let expected: String = text.chars().skip(2).take(25).collect();
    d.select((text, 27), (text, 2));
    // Dragged backwards: the button is at the start, where the pointer ended.
    d.expect(&expected, (0, text, 2));
}

#[test]
fn a_selection_across_emphasis_code_and_a_link_leaves_them_working() {
    let mut d = Driver::new(
        "left **bold** then `code` [linktitle](https://example.test) right",
        600.,
    );
    d.select(("left ", 2), (" right", 4));
    d.expect("ft bold then code linktitle rig", (0, " right", 4));
    let link = d.point(0, "linktitle", 4);
    d.click(link, Modifiers::NONE);
    assert!(
        d.out
            .platform_output
            .commands
            .iter()
            .any(|c| matches!(c, OutputCommand::OpenUrl(url) if url.url == "https://example.test"))
    );
}

#[test]
fn two_paragraphs_and_rendered_breaks_are_joined_as_egui_copies_them() {
    let mut d = Driver::new("first text\nsoft line  \nhard line\n\nsecond text", 592.);
    d.select(("first text", 6), ("second text", 6));
    d.expect("text soft line\nhard line\n\nsecond", (0, "second text", 6));
}

#[test]
fn a_table_cell_and_the_cells_between_are_quoted() {
    let mut d = Driver::new("| A | B |\n| --- | --- |\n| c-left | c-right |", 320.);
    d.select(("c-left", 2), ("c-left", 5));
    d.expect("lef", (0, "c-left", 5));
    d.time += 1.0;
    d.select(("c-left", 2), ("c-right", 4));
    d.expect("left c-ri", (0, "c-right", 4));
}

#[test]
fn code_blocks_are_quoted_and_keep_their_copy_button() {
    let mut d = Driver::new("~~~rs\nlet first = 1;\nlet second = 2;\n~~~", 490.);
    let text = "let first = 1;\nlet second = 2;";
    d.select((text, 4), (text, 25));
    d.expect("first = 1;\nlet second", (0, text, 25));
}

#[test]
fn code_is_quoted_after_it_was_scrolled_sideways() {
    let text = "0123456789".repeat(10);
    let mut d = Driver::new(&format!("~~~\n{text}\n~~~"), 218.);
    let before = d.painted(0, &text).0;
    let at = d.point(0, &text, 8);
    d.step(vec![Event::PointerMoved(at)]);
    d.step(vec![Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(-350., 0.),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Modifiers::NONE,
    }]);
    // egui finishes consuming the smoothed wheel delta over the frames' simulated time.
    for _ in 0..16 {
        d.step(vec![]);
    }
    let (pos, galley) = d.painted(0, &text);
    assert!(pos.x < before.x - 100.);
    let clip = d.out.shapes.iter().find_map(|s| match &s.shape {
        Shape::Text(t) if t.galley.text() == text => Some(s.clip_rect),
        _ => None,
    });
    let clip = clip.unwrap();
    let start = (0..text.len())
        .find(|&i| {
            let x = (pos + galley.pos_from_cursor(cursor(i)).center().to_vec2()).x;
            x > clip.left() + 10.
        })
        .unwrap();
    d.select((&text, start), (&text, start + 4));
    d.expect(&text[start..start + 4], (0, &text, start + 4));
}

#[test]
fn a_neighbour_with_the_same_text_is_not_confused_and_nothing_crosses_replies() {
    let text = "the same reply";
    let mut d = Driver::rows(
        vec![
            committed("r", 0, "assistant", text),
            committed("r", 1, "assistant", text),
            committed("r", 2, "user", "user body"),
        ],
        510.,
    );
    let (a, b) = (d.point(1, text, 4), d.point(1, text, 8));
    d.drag(a, b);
    let quote = d.quote().unwrap();
    assert_eq!(quote.text, "same");
    assert_eq!(
        quote.owner,
        Id::unique(("explain-reply", "r", 1_u64)),
        "the second reply owns it"
    );
    assert!(
        quote.end.y > d.row_end(0, text, 4).y,
        "and it ends below the first"
    );
    d.time += 1.;
    let (a, b) = (d.point(0, text, 4), d.point(1, text, 8));
    d.drag(a, b);
    assert!(d.quote().is_none(), "two replies are not one quote");
    assert_eq!(d.copies(), ["same reply\n\nthe same"]);
}

#[test]
fn the_persons_own_text_and_the_input_are_never_quoted() {
    let text = "the assistant reply";
    let mut d = Driver::rows(
        vec![
            committed("r", 0, "assistant", text),
            committed("r", 1, "user", "user body"),
        ],
        510.,
    );
    let (pos, galley) = d.painted(0, "user body");
    let user = pos + galley.size() * 0.5;
    d.drag(user - vec2(15., 0.), user + vec2(12., 0.));
    assert!(d.quote().is_none());
    // A selection that starts in the reply and runs into the person's text, which the
    // viewer of the reply never saw, shows a highlight beyond the reply.
    d.time += 1.;
    let (a, b) = (d.point(0, text, 4), user + vec2(12., 0.));
    d.drag(a, b);
    assert!(d.quote().is_none(), "{:?}", d.quote());
    assert!(
        d.copies()[0].contains("user"),
        "egui did select the user text"
    );
    d.time += 1.;
    let input = d.input_rect.left_center();
    d.drag(input + vec2(11., 0.), input + vec2(41., 0.));
    assert!(d.quote().is_none());
    d.drag(d.point(0, text, 3), input + vec2(41., 0.));
    assert!(d.quote().is_none());
}

#[test]
fn a_selection_that_goes_away_leaves_no_quote() {
    let text = "left right";
    let mut d = Driver::new(text, 550.);
    d.select((text, 1), (text, 7));
    assert!(d.quote().is_some());
    d.key(Key::Escape, Modifiers::NONE);
    d.step(vec![]);
    assert!(d.quote().is_none());
    assert!(d.copies().is_empty());

    d.time += 1.;
    d.select((text, 1), (text, 7));
    let inside = d.point(0, text, 2);
    d.time += 1.;
    d.click(inside, Modifiers::NONE);
    d.step(vec![]);
    assert!(d.quote().is_none(), "a plain click selects nothing");

    d.time += 1.;
    d.select((text, 1), (text, 7));
    d.cache = history(vec![committed("r", 0, "assistant", "fresh text")]);
    d.step(vec![]);
    d.step(vec![]);
    assert!(
        d.quote().is_none_or(|q| "fresh text".contains(&q.text)),
        "what is highlighted of a replaced reply is of the new text: {:?}",
        d.quote()
    );
    d.cache = history(vec![committed("r", 0, "assistant", text)]);
    d.time += 1.;
    d.step(vec![]);
    d.select((text, 1), (text, 7));
    assert!(d.quote().is_some());
    // Another thread has runs of its own, so that its labels are not the same widgets.
    d.cache.history.insert(
        "next".into(),
        vec![committed("other", 0, "assistant", text)],
    );
    d.thread = ThreadId::new("next").unwrap();
    d.step(vec![]);
    d.step(vec![]);
    assert!(d.quote().is_none(), "another thread");
}

#[test]
fn shift_click_and_the_keyboard_move_the_end_of_the_quote() {
    let text = "first second third";
    let mut d = Driver::new(text, 550.);
    d.select((text, 0), (text, 4));
    d.expect("firs", (0, text, 4));
    let b = d.point(0, text, 9);
    d.time += 1.;
    d.click(b, Modifiers::SHIFT);
    d.expect("first sec", (0, text, 9));
    d.key(Key::ArrowRight, Modifiers::SHIFT);
    d.expect("first seco", (0, text, 10));
    d.key(Key::ArrowLeft, Modifiers::SHIFT);
    d.key(Key::ArrowLeft, Modifiers::SHIFT);
    d.expect("first se", (0, text, 8));
}

#[test]
fn a_double_click_quotes_the_word_egui_selects() {
    let text = "first second third";
    let mut d = Driver::new(text, 550.);
    d.select((text, 0), (text, 4));
    d.time += 1.;
    let target = d.point(0, text, 8);
    d.click(target, Modifiers::NONE);
    d.click(target, Modifiers::NONE);
    d.step(vec![]);
    d.expect("second", (0, text, 12));
}

#[test]
fn the_quote_is_the_highlight_where_egui_copies_a_label_it_does_not_highlight() {
    // A selection that starts or ends exactly at the edge of a label leaves that label with an
    // empty range: egui paints nothing there but copies all of it. The person is quoted what
    // was highlighted.
    for (source, first, second, reverse, highlighted, copied) in [
        ("left **bold** tail", "left ", "bold", false, "bo", "bo"),
        (
            "left **bold** tail",
            "left ",
            "bold",
            true,
            "ft ",
            "ft bold",
        ),
        (
            "left\n\n**bold** tail",
            "left",
            "bold",
            false,
            "bo",
            "left\n\nbo",
        ),
    ] {
        let mut d = Driver::new(source, 560.);
        let (a, b) = if reverse {
            ((second, 0), (first, 2))
        } else {
            ((first, first.len()), (second, 2))
        };
        d.select(a, b);
        let quote = d.quote().unwrap_or_else(|| panic!("{source:?}"));
        assert_eq!(
            quote.text.trim_matches('\n'),
            highlighted,
            "{source:?} {reverse}"
        );
        assert_eq!(d.copies(), [copied], "{source:?} {reverse}");
    }
}

#[test]
fn a_drag_past_the_end_of_the_text_quotes_what_is_highlighted() {
    let mut d = Driver::new(
        "first paragraph\n\nsecond paragraph\n\nthird paragraph",
        560.,
    );
    let a = d.point(0, "first paragraph", 6);
    let (pos, galley) = d.painted(0, "second paragraph");
    // Beyond the right edge of the second paragraph and below it, over nothing.
    let b = pos + vec2(galley.size().x + 30., galley.size().y + 2.);
    d.drag(a, b);
    let quote = d.quote().expect("the selection is of one reply");
    assert!(
        quote.text.starts_with("paragraph\n\nsecond paragraph"),
        "{:?}",
        quote.text
    );
    assert_eq!(d.copies(), [quote.text]);
}

#[test]
fn the_end_follows_a_layer_that_is_moved_and_a_text_that_reflows() {
    let text = "first second third";
    let mut d = Driver::new(text, 550.);
    d.layer_shift = Some(egui::emath::TSTransform::from_translation(vec2(19., 17.)));
    d.step(vec![]);
    d.step(vec![]);
    d.select((text, 4), (text, 9));
    d.expect("t sec", (0, text, 9));

    let text = "A sentence long enough to wrap when the pane becomes narrower than its default.";
    let mut d = Driver::new(text, 582.);
    d.select((text, 4), (text, 47));
    d.expect(&text[4..47], (0, text, 47));
    let old = d.quote().unwrap().end;
    d.width = 188.;
    d.step(vec![]);
    d.step(vec![]);
    d.expect(&text[4..47], (0, text, 47));
    assert!(old.distance(d.quote().unwrap().end) > 20.);
}

#[test]
fn a_selection_whose_end_was_scrolled_out_of_view_is_not_quoted() {
    let mut d = Driver::new(
        &format!("{}\n\nlast line", "earlier paragraph\n\n".repeat(80)),
        500.,
    );
    d.step(vec![]);
    d.select(("last line", 1), ("last line", 7));
    d.expect("ast li", (0, "last line", 7));
    let over = d.point(0, "last line", 3);
    d.step(vec![Event::PointerMoved(over)]);
    d.step(vec![Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0., 900.),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Modifiers::NONE,
    }]);
    for _ in 0..16 {
        d.step(vec![]);
    }
    assert!(d.quote().is_none());
    assert!(d.copies().is_empty());
}

// Given: a selection in a reply, with the button offered at its end
// When: the button is pressed, which deselects the text, and released on it
// Then: the quote is handed over once, and the button is gone
#[test]
fn pressing_the_button_hands_over_the_quote_even_though_the_press_deselects() {
    let text = "first second third";
    let mut d = Driver::new(text, 550.);
    d.select((text, 0), (text, 11));
    let shown = d.shown().unwrap();
    let on = shown.button.center();
    assert!(
        shown.button.min.y >= shown.quote.end.y,
        "below the end of the selection"
    );
    d.step(vec![Event::PointerMoved(on)]);
    d.step(vec![Driver::button(on, true, Modifiers::NONE)]);
    d.step(vec![]);
    assert_eq!(d.quote().unwrap().text, "first secon", "held while pressed");
    assert!(d.clicked.is_none(), "not before the release");
    d.step(vec![Driver::button(on, false, Modifiers::NONE)]);
    assert_eq!(d.clicked.as_deref(), Some("first secon"));
    d.step(vec![]);
    assert!(d.clicked.is_none(), "handed over once");
    assert!(d.shown().is_none());
}

#[test]
fn a_press_that_leaves_the_button_hands_over_nothing() {
    let text = "first second third";
    let mut d = Driver::new(text, 550.);
    d.select((text, 0), (text, 11));
    let on = d.shown().unwrap().button.center();
    d.step(vec![Event::PointerMoved(on)]);
    d.step(vec![Driver::button(on, true, Modifiers::NONE)]);
    let away = d.point(0, text, 2);
    d.step(vec![Event::PointerMoved(away)]);
    d.step(vec![Driver::button(away, false, Modifiers::NONE)]);
    d.step(vec![]);
    assert!(d.clicked.is_none());
    assert!(d.shown().is_none(), "the press had deselected the text");
}

#[test]
fn the_button_waits_for_the_selection_to_be_finished_and_for_a_connection() {
    let text = "first second third";
    let mut d = Driver::new(text, 550.);
    let (a, b) = (d.point(0, text, 0), d.point(0, text, 11));
    d.step(vec![Event::PointerMoved(a)]);
    d.step(vec![Driver::button(a, true, Modifiers::NONE)]);
    d.step(vec![Event::PointerMoved(b)]);
    assert!(d.shown().is_none(), "still dragging");
    d.step(vec![Driver::button(b, false, Modifiers::NONE)]);
    d.step(vec![]);
    assert!(d.shown().is_some());
    d.enabled = false;
    d.step(vec![]);
    assert!(d.shown().is_none(), "no button without a connection");
}

#[test]
fn the_button_stays_inside_the_window_at_its_edges() {
    let text = "a line that runs to the right edge of a narrow window and wraps and wraps";
    let mut d = Driver::new(text, 150.);
    d.height = 180.;
    d.step(vec![]);
    let rows = d.painted(0, text).1.rows.len();
    assert!(rows >= 3);
    d.select((text, 0), (text, text.len()));
    let button = d.shown().unwrap().button;
    let window = d.ctx.content_rect();
    assert!(window.contains_rect(button), "{button:?} inside {window:?}");
}

#[test]
fn the_request_names_what_to_explain_and_quotes_every_line_of_it() {
    let asked = request("first line\n日本語の行");
    assert!(asked.ends_with("\n\n> first line\n> 日本語の行"), "{asked}");
    assert!(asked.starts_with("Explain this part of your earlier reply"));
}

#[test]
fn the_copy_button_of_a_code_block_and_the_link_menu_still_work_beside_a_quote() {
    let code = "let first = 1;\nlet second = 2;";
    let mut d = Driver::new(
        &format!("see [the docs](https://example.test)\n\n~~~rs\n{code}\n~~~"),
        490.,
    );
    d.select((code, 4), (code, 25));
    assert_eq!(d.quote().unwrap().text, "first = 1;\nlet second");
    let (pos, galley) = d.painted(0, "🗐");
    let button = pos + galley.size() * 0.5;
    d.click(button, Modifiers::NONE);
    assert!(
        d.out.platform_output.commands.iter().any(
            |c| matches!(c, OutputCommand::CopyText(s) if s == code || s == "first = 1;\nlet second")
        ),
        "{:?}",
        d.out.platform_output.commands
    );

    d.time += 1.;
    let link = d.point(0, "the docs", 3);
    let secondary = |pressed| Event::PointerButton {
        pos: link,
        button: PointerButton::Secondary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    d.step(vec![Event::PointerMoved(link)]);
    d.step(vec![secondary(true)]);
    d.step(vec![secondary(false)]);
    d.step(vec![]);
    assert!(
        d.out
            .shapes
            .iter()
            .any(|s| matches!(&s.shape, Shape::Text(t) if t.galley.text().contains("Copy URL"))),
        "the link's context menu is drawn"
    );
}

impl Driver {
    /// Scrolls what is under `at` sideways by `dx`, and lets egui finish smoothing it.
    fn scroll_sideways(&mut self, at: Pos2, dx: f32) {
        self.step(vec![Event::PointerMoved(at)]);
        self.step(vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(dx, 0.),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Modifiers::NONE,
        }]);
        for _ in 0..16 {
            self.step(vec![]);
        }
    }

    /// The left of the character `at` of the code `text`, and the clip it is drawn in.
    fn code_x(&self, text: &str, at: usize) -> (f32, Rect) {
        let (pos, galley) = self.painted(0, text);
        let clip = self
            .out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                Shape::Text(t) if t.galley.text() == text => Some(s.clip_rect),
                _ => None,
            })
            .unwrap();
        (pos.x + galley.pos_from_cursor(cursor(at)).left(), clip)
    }
}

// Given: code of two lines, scrolled sideways so that parts of both lines are out of view
// When: it is selected backwards across the lines, and scrolled further
// Then: the whole selection is quoted as egui holds it, and the button stays in view
#[test]
fn a_selection_is_quoted_whole_even_where_the_code_hides_part_of_it() {
    let text = format!("{}\n{}", "0123456789".repeat(10), "abcdefghij".repeat(10));
    let mut d = Driver::new(&format!("~~~\n{text}\n~~~"), 218.);
    d.scroll_sideways(d.point(0, &text, 8), -350.);
    let (_, clip) = d.code_x(&text, 0);
    let first_row = text.split('\n').next().unwrap().len();
    let shown = (0..first_row)
        .find(|&i| d.code_x(&text, i).0 > clip.left() + 10.)
        .unwrap();
    let second = first_row + 1 + shown;
    d.select((&text, second + 12), (&text, shown + 6));
    let whole = d.quote().unwrap();
    assert_eq!(whole.text, text[shown + 6..second + 12]);
    assert_eq!(whole.end.x.round(), d.code_x(&text, shown + 6).0.round());
    assert_eq!(d.copies(), std::slice::from_ref(&whole.text));
    // Scrolled until the end the pointer made is out of view, the whole selection is still
    // quoted and the button is brought into view.
    d.scroll_sideways(d.point(0, &text, shown + 8), -150.);
    let (_, clip) = d.code_x(&text, 0);
    assert!(d.code_x(&text, shown + 6).0 < clip.left());
    let quote = d
        .quote()
        .expect("a selection that is in the reply is offered");
    assert_eq!(quote.text, whole.text);
    assert!(clip.contains(quote.end), "{:?} in {clip:?}", quote.end);
    let button = d.shown().unwrap().button;
    assert!(d.ctx.content_rect().contains_rect(button));
}

// Given: code selected forwards, then scrolled so that its start is out of view
// When: the quote is read
// Then: it is the whole selection, and the button is at the end the pointer made
#[test]
fn the_button_of_a_forward_selection_stays_at_its_end_when_the_start_scrolls_away() {
    let text = "0123456789".repeat(10);
    let mut d = Driver::new(&format!("~~~\n{text}\n~~~"), 218.);
    d.scroll_sideways(d.point(0, &text, 8), -350.);
    let (_, clip) = d.code_x(&text, 0);
    let first = (0..text.len())
        .find(|&i| d.code_x(&text, i).0 > clip.left() + 10.)
        .unwrap();
    d.select((&text, first), (&text, first + 12));
    d.scroll_sideways(d.point(0, &text, first + 8), -60.);
    let quote = d.quote().unwrap();
    assert_eq!(quote.text, text[first..first + 12]);
    assert_eq!(quote.end.x.round(), d.code_x(&text, first + 12).0.round());
}

// Given: a reply of lines of different length, selected backwards from a short line
// When: the quote is read
// Then: the button is at the start the pointer ended on, not at the nearer end
#[test]
fn a_selection_made_backwards_from_a_shorter_line_has_its_button_at_the_start() {
    let (long, short) = ("a rather long first paragraph of the reply", "short");
    let mut d = Driver::new(&format!("{long}\n\n{short}"), 590.);
    d.select((short, 4), (long, 3));
    let quote = d.quote().unwrap();
    assert_eq!(quote.text, format!("{}\n\nshor", &long[3..]));
    let want = d.row_end(0, long, 3);
    assert!(quote.end.distance(want) < 0.6, "{:?} {want:?}", quote.end);
}

// Given: two replies in the list
// When: a drag goes from the very end of the first into the second, or the other way round
// Then: the highlight is of the second only, and is offered as it is shown
#[test]
fn a_highlight_inside_one_reply_is_offered_wherever_the_drag_began() {
    let (left, bottom) = ("left reply", "bottom reply");
    let mut d = Driver::rows(
        vec![
            committed("r", 0, "assistant", left),
            committed("r", 1, "assistant", bottom),
        ],
        510.,
    );
    let (a, b) = (d.point(0, left, left.len()), d.point(0, bottom, 3));
    d.drag(a, b);
    let quote = d.quote().expect("only the second reply is highlighted");
    assert_eq!(quote.owner, Id::unique(("explain-reply", "r", 1_u64)));
    assert_eq!(quote.text.trim_matches('\n'), "bot");
    d.time += 1.;
    d.drag(b, a);
    assert_eq!(d.quote().unwrap().text.trim_matches('\n'), "bot");
}

// Given: a selection in one reply that Esc has cleared
// When: another reply is selected
// Then: it is offered, whatever the earlier drag was
#[test]
fn a_selection_in_another_reply_after_esc_is_offered() {
    let (one, two) = ("first reply text", "second reply text");
    let mut d = Driver::rows(
        vec![
            committed("r", 0, "assistant", one),
            committed("r", 1, "assistant", two),
        ],
        510.,
    );
    d.select((one, 2), (one, 9));
    assert_eq!(d.quote().unwrap().text, "rst rep");
    d.key(Key::Escape, Modifiers::NONE);
    d.step(vec![]);
    assert!(d.quote().is_none());
    d.time += 1.;
    d.select((two, 3), (two, 8));
    let quote = d.quote().unwrap();
    assert_eq!(quote.text, "ond r");
    assert_eq!(quote.owner, Id::unique(("explain-reply", "r", 1_u64)));
}

// Given: an input and a reply
// When: a drag runs from the reply into the input, and from the input into the reply
// Then: the highlight in the reply alone is offered, the input's own with it is not
#[test]
fn a_drag_between_the_reply_and_the_input_is_offered_only_for_the_reply_alone() {
    let text = "the assistant reply";
    let mut d = Driver::new(text, 510.);
    let input = d.input_rect.left_center() + vec2(30., 0.);
    d.drag(d.point(0, text, 3), input);
    let quote = d.quote().expect("only the reply is highlighted");
    assert_eq!(
        quote.text, "the",
        "the input is above: what lies before the press"
    );
    d.time += 1.;
    d.drag(input, d.point(0, text, 8));
    assert!(d.quote().is_none(), "{:?}", d.quote());
}

#[test]
fn a_quote_keeps_the_line_break_that_ends_it() {
    let asked = request("first = 1;\n");
    assert!(asked.ends_with("\n\n> first = 1;\n>"), "{asked:?}");
    let asked = request("one\n\ntwo");
    assert!(asked.ends_with("\n\n> one\n>\n> two"), "{asked:?}");
}
