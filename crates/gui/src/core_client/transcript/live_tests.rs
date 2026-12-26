//! The cards of running tool calls: what they show, how they fold, and how they give way to
//! the committed rows.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use web_time::Instant;

use egui_kittest::{Harness, kittest::Queryable};
use workbench_protocol::{
    events::{EventCursor, EventEnvelope, UiEvent},
    namespaces::{ConversationEvent, execution::ToolActivityStatus},
    wire::{InstanceEpoch, Sequence},
};

use super::tests::{State, body, committed, history, inline, tool_row};
use super::*;
use crate::core_client::tool_activity::{Clock, LiveTools};

fn harness(cache: Cache) -> Harness<'static, State> {
    harness_in(cache, 800.0, false)
}

/// `product`: with the theme and the fonts the app installs, as against egui's own.
fn harness_in(cache: Cache, width: f32, product: bool) -> Harness<'static, State> {
    let state = State {
        cache,
        requested: BTreeSet::new(),
        effects: Vec::new(),
    };
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(width, 600.0))
        .build_ui_state(
            move |ui, state: &mut State| {
                if product {
                    crate::theme::install(ui.ctx());
                }
                let thread = ThreadId::new("thr").unwrap();
                transcript(
                    ui,
                    &mut state.requested,
                    TranscriptView {
                        cache: &state.cache,
                        scope: Scope::Thread(&thread),
                        base: None,
                        chips: None,
                        branch: None,
                        find: None,
                        inline: None,
                    },
                    |_| {},
                    |ui, _| {
                        ui.label("after the cards");
                    },
                    &mut state.effects,
                );
            },
            state,
        )
}

/// Saves what is drawn when `EVORCH_GUI_CAPTURE_DIR` names a directory (for review).
fn capture(harness: &mut Harness<'static, State>, name: &str) {
    if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR") {
        let path = std::path::Path::new(&dir).join(format!("{name}.png"));
        harness.render().unwrap().save(path).unwrap();
    }
}

/// A cache whose live calls are timed by a clock the test moves, in milliseconds.
fn clocked(mut cache: Cache) -> (Cache, Arc<AtomicU64>) {
    let base = Instant::now();
    let moved = Arc::new(AtomicU64::new(0));
    let clock = Clock::from_fn({
        let moved = moved.clone();
        move || base + Duration::from_millis(moved.load(Ordering::SeqCst))
    });
    cache.live_tools = LiveTools::with_clock(clock);
    (cache, moved)
}

fn start(cache: &mut Cache, call: u64, tool_name: &str, input: Option<&str>, elapsed_ms: u64) {
    let mut tool = serde_json::json!({
        "thread": "thr", "run": "r", "call_id": format!("call-{call}"),
        "tool_name": tool_name, "input_summary": format!("summary {call}"),
        "elapsed_ms": elapsed_ms,
    });
    if let Some(input) = input {
        tool["input"] = inline(input);
    }
    cache
        .live_tools
        .start(serde_json::from_value(tool).unwrap());
}

fn finish(cache: &mut Cache, call: u64, duration_ms: u64) {
    cache.live_tools.finish(
        "r",
        &format!("call-{call}"),
        ToolActivityStatus::Succeeded,
        Some(duration_ms),
    );
}

fn lines(count: usize) -> String {
    (0..count)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// Given: a running call whose input is far taller than the card may be
// Then: it is open without being pressed, shows its whole input, and the card stops growing
//       at the limit (what follows the cards stays close), the input scrolling inside
#[test]
fn a_running_card_shows_its_input_and_scrolls_it_inside() {
    let mut cache = Cache::default();
    start(&mut cache, 0, "shell", Some(&lines(300)), 0);
    let mut harness = harness(cache);
    harness.run_steps(3);
    harness.get_by_label("Running");
    harness.get_by_label("Input");
    harness.get_by_label_contains("line 0");
    harness.get_by_label_contains("line 299");
    let top = harness.get_by_label("Running").rect().min.y;
    let after = harness.get_by_label("after the cards").rect().min.y;
    assert!(
        after - top < 420.0,
        "the card is {} tall for 300 lines",
        after - top
    );
}

// Given: a running card, a card the person closed while it ran, and a finished card the
//        person opened
// When: the first two finish
// Then: the first closes itself and shows its core duration; the one closed by hand stays
//       closed; the one opened by hand stays open
#[test]
fn a_finished_card_folds_unless_the_person_set_it() {
    let mut cache = Cache::default();
    start(&mut cache, 0, "shell", Some("auto"), 0);
    start(&mut cache, 1, "shell", Some("closed by hand"), 0);
    start(&mut cache, 2, "shell", Some("opened by hand"), 0);
    finish(&mut cache, 2, 100);
    let mut harness = harness(cache);
    harness.run_steps(3);
    harness.get_by_label("auto");
    harness.get_by_label("closed by hand");
    assert!(
        harness.query_by_label("opened by hand").is_none(),
        "a finished card is closed"
    );
    harness.get_by_label("summary 1").click();
    harness.run_steps(3);
    assert!(harness.query_by_label("closed by hand").is_none());
    harness.get_by_label("summary 2").click();
    harness.run_steps(3);
    harness.get_by_label("opened by hand");

    finish(&mut harness.state_mut().cache, 0, 3_400);
    finish(&mut harness.state_mut().cache, 1, 2_000);
    harness.run_steps(3);
    assert!(harness.query_by_label("auto").is_none(), "folded itself");
    assert!(harness.query_by_label("closed by hand").is_none());
    harness.get_by_label("opened by hand");
    harness.get_by_label("3.4s");
    harness.get_by_label("2.0s");
    harness.get_by_label("0.1s");
}

// Given: a running card, pressed on its padding, and its input text dragged over
// Then: the press closes and opens it; selecting text leaves it open
#[test]
fn a_running_card_opens_on_a_press_and_not_on_a_selection() {
    let mut cache = Cache::default();
    start(&mut cache, 0, "run_js", Some("first line\nsecond line"), 0);
    let mut harness = harness(cache);
    harness.run_steps(3);
    let text = harness.get_by_label("first line\nsecond line").rect();
    harness.hover_at(text.left_top() + egui::vec2(2.0, 2.0));
    harness.run_steps(2);
    harness.drag_at(text.left_top() + egui::vec2(2.0, 2.0));
    harness.run_steps(1);
    harness.hover_at(text.right_bottom() - egui::vec2(2.0, 2.0));
    harness.run_steps(1);
    harness.drop_at(text.right_bottom() - egui::vec2(2.0, 2.0));
    harness.run_steps(3);
    harness.get_by_label("Input");

    let status = harness.get_by_label("Running").rect();
    let padding = egui::pos2(status.right() + 3.0, status.center().y);
    harness.hover_at(padding);
    harness.run_steps(2);
    harness.drag_at(padding);
    harness.drop_at(padding);
    harness.run_steps(3);
    assert!(harness.query_by_label("Input").is_none());
    harness.get_by_label("Running").click();
    harness.run_steps(3);
    harness.get_by_label("Input");
}

// Given: a running run_js call, a running read call, and a clock moved by hand
// Then: the first shows the core's elapsed time plus what the clock moved, the second shows no
//       time, running or after it finishes
#[test]
fn only_the_listed_tools_show_a_time_and_it_follows_the_clock() {
    let (mut cache, clock) = clocked(Cache::default());
    start(&mut cache, 0, "run_js", None, 1_000);
    start(&mut cache, 1, "read", None, 1_000);
    let mut harness = harness(cache);
    harness.run_steps(3);
    harness.get_by_label("1.0s");
    clock.store(11_500, Ordering::SeqCst);
    harness.run_steps(3);
    harness.get_by_label("12.5s");
    assert_eq!(harness.query_all_by_label("12.5s").count(), 1);

    finish(&mut harness.state_mut().cache, 0, 12_400);
    finish(&mut harness.state_mut().cache, 1, 12_400);
    clock.store(60_000, Ordering::SeqCst);
    harness.run_steps(3);
    harness.get_by_label("12.4s");
    assert!(harness.query_by_label("12.5s").is_none());
    assert_eq!(harness.query_all_by_label("12.4s").count(), 1);
}

// Given: a running shell call with a short command and one with a command too long for a narrow
//        card, and a clock moved by hand across the places where the time gains a digit or a unit
//        (9.9s to 10.0s, 59.9s to 1m 00s, 59m 59s to 1h 00m)
// Then: the command stays where it was drawn and so does the line under the card, however wide
//       the time is, and the time and the status mark are still drawn
#[test]
fn a_running_commands_place_does_not_move_with_its_time() {
    const LONG: &str = "cargo build --workspace --all-targets --release && cargo test -p gui -- --nocapture --test-threads=1";
    let times = [
        (400, "0.4s"),
        (9_900, "9.9s"),
        (10_000, "10.0s"),
        (59_900, "59.9s"),
        (60_000, "1m 00s"),
        (3_599_000, "59m 59s"),
        (3_600_000, "1h 00m"),
        (359_999_000, "99h 59m"),
        (360_000_000, "100h 00m"),
    ];
    let mut moved = Vec::new();
    for (width, summary, product) in [
        (800.0, "summary 0", false),
        (260.0, LONG, false),
        (260.0, LONG, true),
        (420.0, LONG, true),
    ] {
        let (mut cache, clock) = clocked(Cache::default());
        let mut tool = serde_json::json!({
            "thread": "thr", "run": "r", "call_id": "call-0", "tool_name": "shell",
            "input_summary": summary, "elapsed_ms": 0,
        });
        tool["input"] = inline("the input");
        cache
            .live_tools
            .start(serde_json::from_value(tool).unwrap());
        let mut harness = harness_in(cache, width, product);
        harness.run_steps(3);
        let mut seen = Vec::new();
        for (ms, text) in times {
            clock.store(ms, Ordering::SeqCst);
            harness.run_steps(3);
            if !product {
                capture(&mut harness, &format!("running_shell_{width}_{text}"));
            }
            harness.get_by_label("Running");
            let time = harness.get_by_label(text).rect();
            let command = harness.get_by_label(summary).rect();
            let after = harness.get_by_label("after the cards").rect().min.y;
            if command.right() > time.left() {
                moved.push(format!(
                    "width {width} (app fonts: {product}): the time {text} is cut off"
                ));
            }
            seen.push((text, command.min, command.max, after));
        }
        let first = seen[0];
        for next in &seen {
            if (next.1, next.2, next.3) != (first.1, first.2, first.3) {
                moved.push(format!(
                    "width {width} (app fonts: {product}): at {} the command is at {:?}..{:?} and the line below at {}, at {} {:?}..{:?} and {}",
                    next.0, next.1, next.2, next.3, first.0, first.1, first.2, first.3
                ));
            }
        }
    }
    assert!(moved.is_empty(), "{}", moved.join("\n"));
}

// Given: committed calls with a duration, one of a listed tool and one of another
// Then: only the listed tool's row shows its time, in the new form
#[test]
fn a_committed_row_shows_its_duration_for_listed_tools_only() {
    let timed = tool_row(
        "r",
        0,
        serde_json::json!({"duration_ms": 65_000}),
        inline("x"),
    );
    let other = tool_row(
        "r",
        1,
        serde_json::json!({"tool_name": "read", "duration_ms": 4_000}),
        inline("x"),
    );
    let mut harness = harness(history(vec![timed, other]));
    harness.run_steps(3);
    harness.get_by_label("1m 05s");
    assert!(harness.query_by_label("4.0s").is_none());
}

// Given: a call that is both running and committed (its start came late)
// Then: only the committed card is drawn, and a success has no mark of its own while the
//       running call keeps its
#[test]
fn a_call_with_a_committed_row_has_no_live_card() {
    let row = tool_row("r", 0, serde_json::json!({}), inline("done"));
    let mut cache = history(vec![row]);
    start(&mut cache, 0, "run_js", None, 0);
    start(&mut cache, 1, "run_js", None, 0);
    let mut harness = harness(cache);
    harness.run_steps(3);
    assert_eq!(harness.query_all_by_label("summary 0").count(), 1);
    assert!(harness.query_by_label("Succeeded").is_none());
    harness.get_by_label("Running");
}

// Given: a running call
// When: its row arrives, then the row of a message the core accepted while it ran, which the
//       core numbers behind it (#2089)
// Then: the live card gives way, and the message is drawn below the call
#[test]
fn a_message_accepted_during_a_call_is_drawn_below_its_committed_row() {
    let mut cache = history(Vec::new());
    cache.at(EventCursor {
        core_epoch: InstanceEpoch(1),
        sequence: Sequence(0),
    });
    start(&mut cache, 0, "run_js", None, 0);
    let mut harness = harness(cache);
    harness.run_steps(3);
    harness.get_by_label("Running");

    let rows = [
        tool_row("r", 0, serde_json::json!({}), inline("done")),
        committed("r", 1, "user", "while it ran"),
    ];
    for (sequence, message) in (1..).zip(rows) {
        assert!(harness.state_mut().cache.event(EventEnvelope {
            subscription_id: SubscriptionId::new("sub").unwrap(),
            cursor: EventCursor {
                core_epoch: InstanceEpoch(1),
                sequence: Sequence(sequence),
            },
            event: UiEvent::Conversation(ConversationEvent::MessageCommitted { message }),
            caused_by_request_id: None,
        }));
        harness.run_steps(3);
    }
    assert!(harness.query_by_label("Running").is_none());
    let call = harness.get_by_label("1 tool call").rect();
    let message = harness.get_by_label("You: while it ran").rect();
    assert!(call.max.y <= message.min.y, "{call:?} {message:?}");
}

// Given: committed and live calls that succeeded, failed and were interrupted
// Then: only a success has no mark; the others say how they ended
#[test]
fn only_a_call_that_did_not_succeed_is_marked() {
    let failed = tool_row("r", 0, serde_json::json!({"status": "failed"}), inline("x"));
    let mut cache = history(vec![
        failed,
        tool_row("r", 1, serde_json::json!({}), inline("x")),
    ]);
    for (call, status) in [
        (2, ToolActivityStatus::Succeeded),
        (3, ToolActivityStatus::Interrupted),
        (4, ToolActivityStatus::Failed),
    ] {
        start(&mut cache, call, "run_js", None, 0);
        cache
            .live_tools
            .finish("r", &format!("call-{call}"), status, None);
    }
    let mut harness = harness(cache);
    harness.run_steps(3);
    for call in 0..5 {
        harness.get_by_label(&format!("summary {call}"));
    }
    assert!(harness.query_by_label("Succeeded").is_none());
    assert!(harness.query_by_label("Running").is_none());
    assert_eq!(harness.query_all_by_label("Failed").count(), 2);
    assert_eq!(harness.query_all_by_label("Interrupted").count(), 1);
}

/// Whether a frame drawn now asks to be redrawn later. The ask is a delay shorter than the
/// harness's frame time, which egui reports as zero.
fn asks_to_redraw(harness: &mut Harness<'static, State>) -> bool {
    let asked = Arc::new(AtomicU64::new(0));
    harness.ctx.set_request_repaint_callback({
        let asked = asked.clone();
        move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
        }
    });
    harness.step();
    asked.load(Ordering::SeqCst) > 0
}

// Given: a running call of a tool whose time is not shown, in view
// When: frames are drawn, and then the call finishes
// Then: a frame asks to be redrawn while it runs and none does after
#[test]
fn a_running_card_is_redrawn_only_while_it_runs() {
    let mut cache = Cache::default();
    start(&mut cache, 0, "read", None, 0);
    let mut harness = harness(cache);
    harness.run_steps(3);
    assert!(asks_to_redraw(&mut harness));

    finish(&mut harness.state_mut().cache, 0, 100);
    harness.run_steps(3);
    assert!(!asks_to_redraw(&mut harness));
}

// Given: a running call far below what is in view
// Then: no frame asks to be redrawn for it until it is scrolled to
#[test]
fn a_running_card_out_of_view_is_not_redrawn() {
    let questions = (0..60)
        .map(|index| committed("r", index, "user", &format!("Question {index}")))
        .collect();
    let mut cache = history(questions);
    start(&mut cache, 0, "read", None, 0);
    let mut harness = harness(cache);
    harness.run_steps(3);
    assert!(asks_to_redraw(&mut harness));

    harness.get_by_label("You: Question 0").scroll_to_me();
    harness.run_steps(3);
    assert!(!asks_to_redraw(&mut harness));
}

// Given: a running call whose header is above the view while its input is in view
// Then: no frame asks to be redrawn for it
#[test]
fn a_running_card_with_only_its_input_in_view_is_not_redrawn() {
    let mut cache = Cache::default();
    start(&mut cache, 0, "read", Some(&lines(300)), 0);
    let mut harness = harness(cache);
    harness.set_size(egui::vec2(800.0, 120.0));
    harness.run_steps(3);
    harness.get_by_label_contains("line 299");
    assert!(!asks_to_redraw(&mut harness));
}

// Given: a finished card the person opened
// When: its committed row replaces it
// Then: the card is still open, now with the result
#[test]
fn the_state_of_a_card_carries_over_to_its_committed_row() {
    let mut cache = Cache::default();
    start(&mut cache, 0, "run_js", Some("the code"), 0);
    finish(&mut cache, 0, 100);
    let mut harness = harness(cache);
    harness.run_steps(3);
    harness.get_by_label("summary 0").click();
    harness.run_steps(3);
    harness.get_by_label("the code");

    let row = tool_row(
        "r",
        0,
        serde_json::json!({"input": inline("the code")}),
        inline("the result"),
    );
    let state = harness.state_mut();
    state.cache.history.insert("thr".into(), vec![row]);
    state.cache.live_tools.committed("r", "call-0");
    harness.run_steps(3);
    harness.get_by_label("the code");
    harness.get_by_label("the result");
    assert_eq!(harness.query_all_by_label("summary 0").count(), 1);
}

// Given: twenty running cards with tall inputs, scrolled so the ninth is in view
// When: the first finishes and folds, and then its committed row replaces it
// Then: the ninth stays where it was on screen after each
#[test]
fn a_card_folding_above_the_view_keeps_the_view_in_place() {
    let mut cache = Cache::default();
    for call in 0..20 {
        start(&mut cache, call, "shell", Some(&lines(14)), 0);
    }
    let mut harness = harness(cache);
    harness.run_steps(4);
    harness.get_by_label("summary 8").scroll_to_me();
    harness.run_steps(12);
    let before = harness.get_by_label("summary 8").rect();
    assert_eq!(harness.query_all_by_label("Input").count(), 20);

    finish(&mut harness.state_mut().cache, 0, 100);
    harness.run_steps(4);
    assert_eq!(harness.query_all_by_label("Input").count(), 19, "it folded");
    let folded = harness.get_by_label("summary 8").rect();
    assert!(
        (folded.min.y - before.min.y).abs() < 1.0,
        "the card moved from {before:?} to {folded:?} as the one above folded"
    );

    let row = tool_row("r", 0, serde_json::json!({}), inline("done"));
    let state = harness.state_mut();
    state.cache.history.insert("thr".into(), vec![row]);
    state.cache.live_tools.committed("r", "call-0");
    harness.run_steps(4);
    let after = harness.get_by_label("summary 8").rect();
    assert!(
        (after.min.y - folded.min.y).abs() < 1.0,
        "the card moved from {folded:?} to {after:?} as its neighbour was recorded"
    );
}

/// What an opened card keeps free above it and a closed one does not: a card that closes
/// moves its header up by this much, whichever way the view stays on it.
const OPEN_CARD_GAP: f32 = 2.0;

fn label_top(harness: &Harness<'_, State>, call: u64) -> f32 {
    harness
        .get_by_label(&format!("summary {call}"))
        .rect()
        .min
        .y
}

// Given: twenty running cards with tall inputs, scrolled so that a card sits at the top of the
//        view, where the view is anchored on it, below committed calls
// When: that very call is committed, after its finish was told and before it
// Then: the call stays where it was on screen, though its row goes in front of the live cards
#[test]
fn the_card_the_view_is_anchored_on_keeps_its_place_when_it_is_committed() {
    for finished_first in [true, false] {
        // Committed calls above, so that the row of the call lands well below the top of the
        // transcript and the view can follow it there.
        let earlier = (100..130)
            .map(|index| tool_row("r", index, serde_json::json!({}), inline("done")))
            .collect();
        let mut cache = history(earlier);
        for call in 0..20 {
            start(&mut cache, call, "shell", Some(&lines(14)), 0);
        }
        let mut harness = harness(cache);
        harness.run_steps(4);
        harness.get_by_label("summary 8").scroll_to_me();
        harness.run_steps(12);
        // The first card that starts in view is the anchor.
        let anchor = (0..20)
            .filter(|&call| label_top(&harness, call) >= 20.0)
            .min_by(|&a, &b| label_top(&harness, a).total_cmp(&label_top(&harness, b)))
            .unwrap();
        let before = label_top(&harness, anchor);
        if finished_first {
            finish(&mut harness.state_mut().cache, anchor, 100);
            harness.run_steps(4);
            let folded = label_top(&harness, anchor);
            assert!(
                (folded - before).abs() < 1.0 + OPEN_CARD_GAP,
                "{before} to {folded}"
            );
        }
        let row = tool_row("r", anchor, serde_json::json!({}), inline("done"));
        let state = harness.state_mut();
        state.cache.history.get_mut("thr").unwrap().push(row);
        state
            .cache
            .live_tools
            .committed("r", &format!("call-{anchor}"));
        harness.run_steps(4);
        let after = label_top(&harness, anchor);
        assert!(
            (after - before).abs() < 1.0 + OPEN_CARD_GAP,
            "call {anchor} moved from {before} to {after} (finish told first: {finished_first})"
        );
    }
}

// Given: twenty running cards whose inputs are bodies not read yet, the view at the newest
// When: it is scrolled to the first card
// Then: only the cards that can be in view ask for their body, each with its place kept, and
//       the first asks once it comes into view
#[test]
fn a_running_cards_input_is_read_only_while_it_can_be_in_view() {
    // A transcript already at its newest, as one being read while the agent works is.
    let earlier = (100..130)
        .map(|index| tool_row("r", index, serde_json::json!({}), inline("done")))
        .collect();
    let mut harness = harness(history(earlier));
    harness.run_steps(6);
    let cache = &mut harness.state_mut().cache;
    for call in 0..20 {
        let mut tool = serde_json::json!({
            "thread": "thr", "run": "r", "call_id": format!("call-{call}"),
            "tool_name": "shell", "input_summary": format!("summary {call}"),
            "elapsed_ms": 0,
        });
        tool["input"] = body(&format!("in-{call}"));
        cache
            .live_tools
            .start(serde_json::from_value(tool).unwrap());
    }
    harness.run_steps(6);
    // The lines the unread inputs stand for, in the order of the calls.
    let lines = |harness: &Harness<'_, State>| {
        harness
            .query_all_by_label_contains("Loading message")
            .map(|node| node.rect())
            .collect::<Vec<_>>()
    };
    let lines_before = lines(&harness);
    assert_eq!(lines_before.len(), 20, "each keeps its line");
    let view = harness.ctx.content_rect();
    let requested = harness.state().requested.clone();
    let (mut above, mut inside, mut below) = (0, 0, 0);
    for (call, line) in lines_before.iter().enumerate() {
        let asked = requested.contains(&format!("in-{call}"));
        if line.max.y < view.min.y {
            above += 1;
            assert!(!asked, "call {call} is above the view at {line:?}");
        } else if line.min.y > view.max.y {
            below += 1;
            assert!(!asked, "call {call} is below the view at {line:?}");
        } else if line.min.y >= view.min.y && line.max.y <= view.max.y {
            inside += 1;
            assert!(asked, "call {call} is in view at {line:?}");
        }
    }
    assert!(
        above > 0 && inside > 0,
        "{above} above, {inside} in view, {below} below"
    );

    harness.get_by_label("summary 0").scroll_to_me();
    harness.run_steps(12);
    assert!(harness.state().requested.contains("in-0"));
}

/// What the transcript of `cache` asks to be redrawn after, in the last of a few frames drawn at
/// the clock `time` (seconds): the delays it asks for, on the desktop or on the Web.
pub(super) fn tick_delays(cache: &Cache, time: f64, web: bool) -> Vec<Duration> {
    let ctx = egui::Context::default();
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    ctx.set_repaint_observer({
        let asked = asked.clone();
        move |info| asked.lock().unwrap().push(info.delay)
    });
    let mut shell = crate::core_client::web_shell::WebShell::default();
    let mut requested = BTreeSet::new();
    let thread = ThreadId::new("thr").unwrap();
    for _ in 0..3 {
        asked.lock().unwrap().clear();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(time),
                ..Default::default()
            },
            |ui| {
                if web {
                    shell.begin_frame(ui.ctx(), crate::core_client::web_shell::Layout::Dock);
                }
                transcript(
                    ui,
                    &mut requested,
                    TranscriptView {
                        cache,
                        scope: Scope::Thread(&thread),
                        base: None,
                        chips: None,
                        branch: None,
                        find: None,
                        inline: None,
                    },
                    |_| {},
                    |_, _| {},
                    &mut Vec::new(),
                );
            },
        );
        output.textures_delta.clear();
    }
    let asked = asked.lock().unwrap();
    asked
        .iter()
        .copied()
        .filter(|delay| !delay.is_zero())
        .collect()
}

pub(super) fn is_about(delays: &[Duration], expected_ms: f64) -> bool {
    !delays.is_empty()
        && delays
            .iter()
            .all(|delay| (delay.as_secs_f64() * 1000.0 - expected_ms).abs() < 1.0)
}

// Given: a running call in view
// When: frames are drawn at different times of the desktop's clock
// Then: the next redraw is asked for at the next multiple of 100 ms, and in the Web 50 ms after
#[test]
fn a_running_card_is_redrawn_at_the_next_tenth_of_a_second_on_the_desktop() {
    let mut cache = Cache::default();
    start(&mut cache, 0, "read", None, 0);
    for (time, expected_ms) in [(12.34, 60.0), (12.30, 100.0), (12.399, 1.0), (12.0, 100.0)] {
        let delays = tick_delays(&cache, time, false);
        assert!(is_about(&delays, expected_ms), "at {time}: {delays:?}");
    }
    for time in [12.34, 12.30] {
        let delays = tick_delays(&cache, time, true);
        assert!(is_about(&delays, 50.0), "Web at {time}: {delays:?}");
    }
}

fn rect_of(harness: &Harness<'static, State>, label: &str) -> egui::Rect {
    harness.get_by_label(label).rect()
}

// Given: three closed calls one after another, and a run of two folded behind its reply
// Then: a closed call is one line 24 high (its header 20 and 2 of padding on each side) and the
//       calls touch each other; the header of the folded run is 20 high
#[test]
fn closed_calls_are_one_line_of_24_and_touch_each_other() {
    let rows = (0..3)
        .map(|index| tool_row("r", index, serde_json::json!({}), inline("done")))
        .collect();
    let mut harness = harness_in(history(rows), 800.0, true);
    harness.run_steps(4);
    let (first, second, third) = (
        rect_of(&harness, "summary 0"),
        rect_of(&harness, "summary 1"),
        rect_of(&harness, "summary 2"),
    );
    for (above, below) in [(first, second), (second, third)] {
        assert!(
            (below.center().y - above.center().y - 24.0).abs() < 0.5,
            "{above:?} {below:?}"
        );
    }

    let mut folded = vec![
        tool_row("r", 0, serde_json::json!({}), inline("done")),
        tool_row("r", 1, serde_json::json!({}), inline("done")),
    ];
    folded.push(committed("r", 2, "assistant", "reply"));
    let mut harness = harness_in(history(folded), 800.0, true);
    harness.run_steps(4);
    let header = harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "2 tool calls")
        .rect();
    assert!((header.height() - 20.0).abs() < 0.5, "{header:?}");
}

// Given: a call opened by pressing it
// Then: its title and text sit 2 apart (and the text block has 6 of padding), and the opened
//       call keeps 2 free above it that a closed one does not
#[test]
fn an_opened_call_keeps_its_titles_2_from_their_text() {
    let call = tool_row(
        "r",
        0,
        serde_json::json!({"input": inline("the input")}),
        inline("the output"),
    );
    let mut harness = harness_in(history(vec![call]), 800.0, true);
    harness.run_steps(4);
    let closed = rect_of(&harness, "summary 0");
    harness.get_by_label("summary 0").click();
    harness.run_steps(4);
    let opened = rect_of(&harness, "summary 0");
    assert!(
        (opened.min.y - closed.min.y - 2.0).abs() < 0.5,
        "{closed:?} {opened:?}"
    );
    for (title, text) in [("Input", "the input"), ("Output", "the output")] {
        let (title, text) = (rect_of(&harness, title), rect_of(&harness, text));
        assert!(
            (text.min.y - title.max.y - (2.0 + 6.0)).abs() < 0.5,
            "{title:?} {text:?}"
        );
    }
}
