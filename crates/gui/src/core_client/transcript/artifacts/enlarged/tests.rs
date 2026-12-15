//! The enlarged page as a window shows it: the modal, what its header offers, and that nothing
//! the person does in it is acted on in the frame it is seen in, nor when something else took
//! the screen in that frame.
use std::cell::Cell;
use std::rc::Rc;

use egui::{Event, Key, Modifiers, PointerButton, Pos2, pos2, vec2};
use egui_kittest::{Harness, kittest::Queryable};

use super::super::tests::{
    Draw, Live, LiveStage, LiveState, artifact, card, click_at, declared_of, in_default_app, key,
    live_harness, opened, over_frame_of, reference, signals, summary, texture,
};
use super::*;
use crate::core_client::inline_live::inline_page_has_focus;

const SIZE: egui::Vec2 = egui::vec2(800.0, 600.0);

fn report() -> Vec<workbench_protocol::views::CommittedMessage> {
    vec![card(
        "r",
        7,
        "thr",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    )]
}

/// The card of the report as the live page, enlarged, in its `stage`.
fn enlarged(stage: LiveStage) -> Harness<'static, LiveState> {
    let mut harness = live_harness(report(), SIZE);
    let still = texture(&harness, "still");
    let state = harness.state_mut();
    state.live = Some(Live {
        card: key(7, 0),
        stage,
        frame: None,
        still: Some(still),
    });
    state.enlarged = true;
    state.epoch = 5;
    harness.run_steps(4);
    signals(&mut harness);
    harness
}

/// One frame, and what the cards said in it.
fn frame(harness: &mut Harness<'_, LiveState>) -> Vec<InlineSignal> {
    harness.step();
    signals(harness)
}

fn pointer(harness: &Harness<'_, LiveState>, pos: Pos2, pressed: bool) {
    harness.event(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    });
}

fn escape(harness: &Harness<'_, LiveState>) {
    harness.event(Event::Key {
        key: Key::Escape,
        physical_key: Some(Key::Escape),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
}

fn page_center(harness: &Harness<'_, LiveState>) -> Pos2 {
    harness
        .get_by_label("Live preview of Report")
        .rect()
        .center()
}

/// Presses and releases at `pos`; returns what the frame of the release and the frame after it
/// said, the first being the one that saw the click.
fn tap(harness: &mut Harness<'_, LiveState>, pos: Pos2) -> (Vec<InlineSignal>, Vec<InlineSignal>) {
    harness.hover_at(pos);
    frame(harness);
    pointer(harness, pos, true);
    frame(harness);
    pointer(harness, pos, false);
    let seen = frame(harness);
    (seen, frame(harness))
}

fn shrinks(said: &[InlineSignal]) -> usize {
    said.iter()
        .filter(|signal| matches!(signal, InlineSignal::Shrink))
        .count()
}

fn reopens(said: &[InlineSignal]) -> usize {
    said.iter()
        .filter(|signal| matches!(signal, InlineSignal::Reopen))
        .count()
}

/// The page's events that `said` carries, of the kind `pick` selects.
fn page_events(said: &[InlineSignal], pick: impl Fn(&Event) -> bool) -> usize {
    declared_of(said)
        .iter()
        .flat_map(|declared| declared.events.iter())
        .filter(|event| pick(event))
        .count()
}

fn presses(said: &[InlineSignal]) -> usize {
    page_events(said, |event| {
        matches!(event, Event::PointerButton { pressed: true, .. })
    })
}

fn releases(said: &[InlineSignal]) -> usize {
    page_events(said, |event| {
        matches!(event, Event::PointerButton { pressed: false, .. })
    })
}

fn escapes(said: &[InlineSignal]) -> usize {
    page_events(said, |event| {
        matches!(
            event,
            Event::Key {
                key: Key::Escape,
                pressed: true,
                ..
            }
        )
    })
}

// Given: a live page shown enlarged
// Then: the window has one standard modal, kept 24 points from the window's edge, with the page,
//       the "Live" mark, the hint and the close button; the card keeps its place, and the modal
//       alone speaks for the page, at the size the page area has
#[test]
fn the_enlarged_page_is_a_standard_modal_with_its_own_header() {
    let mut harness = enlarged(LiveStage::Live);
    let content = harness.ctx.content_rect();
    crate::theme::widgets::assert_standard_modal(harness.output(), content);
    harness.get_by_label("Live preview of Report");
    harness.get_by_label("Close enlarged view");
    harness.get_by_label("Report (enlarged)");
    harness.get_by_label("Esc to close");
    harness.get_by_label("Live");
    let area = harness
        .ctx
        .memory(|memory| memory.area_rect(modal_id()))
        .expect("the modal is shown");
    assert!(
        (area.width() - (content.width() - 48.0)).abs() <= 1.0
            && (area.height() - (content.height() - 48.0)).abs() <= 1.0,
        "{area:?} in {content:?}"
    );

    let said = frame(&mut harness);
    let declared = declared_of(&said);
    assert_eq!(declared.len(), 1, "only the modal speaks: {said:?}");
    assert_eq!(declared[0].card, key(7, 0));
    assert!(declared[0].visible);
    assert_eq!(declared[0].viewport, page_size(&harness.ctx));
}

// Given: the same live page in its card, and a card that is not the page
// Then: the "Live" mark is in the modal only
#[test]
fn the_live_mark_is_in_the_modal_only() {
    let mark = "Live";
    let mut harness = enlarged(LiveStage::Live);
    harness.get_by_label(mark);
    harness.state_mut().enlarged = false;
    harness.run_steps(3);
    harness.get_by_label("Live preview of Report");
    assert!(harness.query_by_label(mark).is_none());
    harness.state_mut().live = None;
    harness.run_steps(3);
    assert!(harness.query_by_label(mark).is_none());
}

// Given: a card that is the live page, and one that is a still picture
// When: its Expand is pressed
// Then: it asks to be enlarged, at the size the modal gives the page, and opens nothing
#[test]
fn expand_asks_for_the_modal_at_the_size_of_the_modal() {
    for live in [true, false] {
        let mut harness = live_harness(report(), SIZE);
        if live {
            harness.state_mut().live = Some(Live {
                card: key(7, 0),
                stage: LiveStage::Live,
                frame: None,
                still: None,
            });
        }
        harness.run_steps(4);
        signals(&mut harness);
        harness.get_by_label("Expand Report").click();
        harness.run_steps(2);
        let said = signals(&mut harness);
        let asked: Vec<_> = said
            .iter()
            .filter_map(|signal| match signal {
                InlineSignal::Enlarge {
                    card,
                    artifact,
                    viewport,
                } => Some((card, artifact, viewport)),
                _ => None,
            })
            .collect();
        assert_eq!(asked.len(), 1, "live={live}: {said:?}");
        assert_eq!(*asked[0].0, key(7, 0));
        assert_eq!(*asked[0].1, reference(1));
        assert_eq!(*asked[0].2, page_size(&harness.ctx));
        assert!(opened(&mut harness.state_mut().state).is_empty());
    }
}

// Given: a window with no renderer, a transcript with no live page, a card of the parent
//        conversation, a picture known to be unavailable
// Then: none offers Expand, from the first frame on; a press on the picture of the first asks
//       for nothing (no live page, and no pane)
#[test]
fn where_a_page_cannot_run_nothing_offers_to_enlarge_it() {
    let mut harness = live_harness(report(), SIZE);
    harness.state_mut().can_run = false;
    harness.run_steps(1);
    assert!(
        harness.query_by_label("Expand Report").is_none(),
        "the very first frame already lacks it"
    );
    harness.run_steps(2);
    let at = over_frame_of(&harness, "Report");
    click_at(&mut harness, at);
    assert!(signals(&mut harness).is_empty());
    assert!(opened(&mut harness.state_mut().state).is_empty());

    let mut harness = live_harness(report(), SIZE);
    harness.state_mut().host = false;
    harness.run_steps(3);
    assert!(harness.query_by_label("Expand Report").is_none());

    let mut harness = live_harness(report(), SIZE);
    harness
        .state()
        .state
        .cache
        .card_snapshots
        .unavailable(&reference(1));
    harness.run_steps(3);
    assert!(harness.query_by_label("Expand Report").is_none());

    let inherited = vec![card(
        "r",
        7,
        "parent",
        serde_json::json!([artifact(1, "Report", "text/html", None)]),
    )];
    let mut harness = live_harness(inherited, SIZE);
    harness
        .state_mut()
        .state
        .cache
        .threads
        .insert("parent".into(), summary("parent", "p-1"));
    harness.run_steps(3);
    assert!(harness.query_by_label("Expand Report").is_none());
}

// Given: an enlarged page, shown for a while
// When: the page is pressed
// Then: the press reaches the page in the frame after the one that saw it, and only once
#[test]
fn a_press_on_the_page_reaches_it_one_frame_later_and_once() {
    let mut harness = enlarged(LiveStage::Live);
    let at = page_center(&harness);
    harness.hover_at(at);
    frame(&mut harness);
    pointer(&harness, at, true);
    let seen = frame(&mut harness);
    assert_eq!(presses(&seen), 0, "{seen:?}");
    let next = frame(&mut harness);
    assert_eq!(presses(&next), 1, "{next:?}");
    assert_eq!(presses(&frame(&mut harness)), 0, "used once");
}

// Given: a frame that is drawn in two passes (something asked for a second look)
// When: the page is pressed in it
// Then: neither pass hands the press to the page, the second pass does not wipe it, and the
//       next frame does, in its pass that is in view (its first, to be thrown away, is not), once
#[test]
fn a_frame_of_two_passes_does_not_settle_what_it_saw() {
    let mut harness = enlarged(LiveStage::Live);
    let again = Rc::new(Cell::new(false));
    let flag = again.clone();
    harness.state_mut().before = Some(Box::new(move |ctx| {
        if flag.get() && ctx.current_pass_index() == 0 {
            ctx.request_discard("a second look");
        }
    }));
    let at = page_center(&harness);
    harness.hover_at(at);
    frame(&mut harness);
    pointer(&harness, at, true);
    again.set(true);
    let seen = frame(&mut harness);
    again.set(false);
    assert_eq!(declared_of(&seen).len(), 2, "two passes: {seen:?}");
    assert_eq!(presses(&seen), 0);
    again.set(true);
    let next = frame(&mut harness);
    again.set(false);
    assert_eq!(declared_of(&next).len(), 2, "two passes again: {next:?}");
    assert_eq!(presses(&next), 1, "{next:?}");
    assert_eq!(presses(&frame(&mut harness)), 0, "used once");
}

// Given: an enlarged page whose page area has no keyboard
// When: Escape is pressed, a click lands outside the modal, and its close button is pressed
// Then: each closes it in the frame after the one that saw it, once
#[test]
fn closing_the_modal_is_settled_in_the_next_frame_and_once() {
    let mut harness = enlarged(LiveStage::Live);
    escape(&harness);
    let seen = frame(&mut harness);
    assert_eq!(shrinks(&seen), 0, "{seen:?}");
    assert_eq!(shrinks(&frame(&mut harness)), 1);
    assert_eq!(shrinks(&frame(&mut harness)), 0, "once");

    let (seen, next) = tap(&mut harness, pos2(5.0, 5.0));
    assert_eq!(shrinks(&seen), 0, "the click on the backdrop: {seen:?}");
    assert_eq!(shrinks(&next), 1);

    let close = harness.get_by_label("Close enlarged view").rect().center();
    let (seen, next) = tap(&mut harness, close);
    assert_eq!(shrinks(&seen), 0, "the close button: {seen:?}");
    assert_eq!(shrinks(&next), 1);
}

#[test]
fn an_enlarged_page_is_still_interactive_when_its_card_is_far_above_the_window() {
    use crate::core_client::transcript::{tests::committed, window_metrics};

    let mut rows = report();
    rows.extend((8..260).map(|index| committed("r", index, "assistant", "A later reply.")));
    let mut harness = live_harness(rows.clone(), SIZE);
    {
        let still = texture(&harness, "report");
        let state = harness.state_mut();
        state.state.cache.seed_history("thr", rows);
        state.live = Some(Live {
            card: key(7, 0),
            stage: LiveStage::Live,
            frame: None,
            still: Some(still),
        });
    }
    harness.run_steps(6);
    let report_position = harness.get_by_label("Report").rect();
    assert!(report_position.max.y < -3.0 * SIZE.y);
    assert!(window_metrics(&harness.ctx).skipped > 180);

    harness.state_mut().enlarged = true;
    harness.run_steps(4);
    assert!(
        harness
            .ctx
            .memory(|memory| memory.areas().visible_last_frame(&modal_layer()))
    );
    assert!(
        harness
            .query_all_by_role(egui::accesskit::Role::Dialog)
            .count()
            > 0
    );
    harness.get_by_label("Report (enlarged)");
    let center = page_center(&harness);
    let (seen, next) = tap(&mut harness, center);
    assert_eq!(presses(&seen) + presses(&next), 1);
    assert!(inline_page_has_focus(&harness.ctx));
    escape(&harness);
    let seen = frame(&mut harness);
    let next = frame(&mut harness);
    assert_eq!(escapes(&seen) + escapes(&next), 1);
    let close = harness.get_by_label("Close enlarged view").rect().center();
    let (seen, next) = tap(&mut harness, close);
    assert_eq!(shrinks(&seen) + shrinks(&next), 1);
    harness.state_mut().enlarged = false;
    harness.run_steps(4);
    assert_eq!(harness.get_by_label("Report").rect(), report_position);
}

// Given: the page has the keyboard
// When: Escape is pressed
// Then: it goes to the page, and the modal stays
#[test]
fn escape_goes_to_the_page_while_it_has_the_keyboard() {
    let mut harness = enlarged(LiveStage::Live);
    let at = page_center(&harness);
    tap(&mut harness, at);
    assert!(inline_page_has_focus(&harness.ctx));
    harness.get_by_label("Keys go to the page \u{b7} Esc too");
    escape(&harness);
    let seen = frame(&mut harness);
    let next = frame(&mut harness);
    assert_eq!(shrinks(&seen) + shrinks(&next), 0);
    assert_eq!(escapes(&next), 1, "{next:?}");
}

// Given: an enlarged page that was lost, and one that is unavailable
// Then: the lost one offers to open it again, and the press is settled in the next frame; the
//       unavailable one gives its reason and no button but the close
#[test]
fn a_lost_page_offers_to_open_again_and_an_unavailable_one_does_not() {
    let mut harness = enlarged(LiveStage::Lost("gone".to_owned()));
    let again = harness.get_by_label(REOPEN_LABEL).rect().center();
    let (seen, next) = tap(&mut harness, again);
    assert_eq!(reopens(&seen), 0, "{seen:?}");
    assert_eq!(reopens(&next), 1);

    let mut harness = enlarged(LiveStage::Unavailable("no renderer".to_owned()));
    assert!(harness.query_by_label(REOPEN_LABEL).is_none());
    assert!(harness.query_by_label("Open").is_none());
    harness.get_by_label("Close enlarged view");
    assert!(declared_of(&frame(&mut harness)).iter().all(|d| !d.focused));
}

// Given: the wheel over an enlarged page
// When: the page has no keyboard, and then when it has
// Then: the page gets the wheel only in the second case
#[test]
fn the_wheel_reaches_the_enlarged_page_only_while_it_has_the_keyboard() {
    let wheel = |harness: &mut Harness<'_, LiveState>| {
        harness.event(Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            source: egui::MouseWheelSource::Wheel,
            delta: vec2(0.0, -40.0),
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
        });
        frame(harness);
        let said = frame(harness);
        declared_of(&said)
            .iter()
            .any(|d| d.surface.is_some_and(|s| s.hovered) && d.events.iter().any(is_wheel))
    };
    fn is_wheel(event: &Event) -> bool {
        matches!(event, Event::MouseWheel { .. })
    }
    let mut harness = enlarged(LiveStage::Live);
    let at = page_center(&harness);
    harness.hover_at(at);
    frame(&mut harness);
    assert!(!wheel(&mut harness), "without the keyboard");
    tap(&mut harness, at);
    assert!(wheel(&mut harness), "with the keyboard");
}

// Given: the first frame of the modal, which is measured before it is shown
// When: Escape is pressed in that very frame
// Then: it does not reach the page and does not close the modal
#[test]
fn what_arrives_while_the_modal_is_only_measured_is_not_for_it() {
    let mut harness = live_harness(report(), SIZE);
    harness.state_mut().live = Some(Live {
        card: key(7, 0),
        stage: LiveStage::Live,
        frame: None,
        still: None,
    });
    harness.state_mut().enlarged = true;
    harness.state_mut().epoch = 5;
    escape(&harness);
    let mut said = Vec::new();
    for _ in 0..4 {
        said.extend(frame(&mut harness));
    }
    assert_eq!(shrinks(&said), 0, "{said:?}");
    assert_eq!(presses(&said) + escapes(&said), 0, "{said:?}");
}

// Given: a transcript the live page is not offered in (a held cut)
// Then: no modal is shown
#[test]
fn a_transcript_without_a_host_shows_no_modal() {
    let mut harness = enlarged(LiveStage::Live);
    harness.state_mut().host = false;
    harness.run_steps(3);
    assert!(harness.query_by_label("Close enlarged view").is_none());
}

// ---- what takes the screen in the frame the modal records ---------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Upper {
    Nothing,
    Confirm,
    /// A popup that is open before the frame.
    Popup,
    /// A popup that is opened in the pass, after the modal is drawn.
    PopupInPass,
    /// A popup that is opened in the first pass only, which is drawn again without it.
    PopupInFirstPass,
}

fn popup_id() -> egui::Id {
    egui::Id::unique("test-popup")
}

/// What another part of the window draws in a frame, as the test says.
fn upper_ui(what: Rc<Cell<Upper>>) -> Draw {
    Box::new(move |ctx| match what.get() {
        Upper::Nothing => {}
        Upper::PopupInFirstPass => {
            if ctx.current_pass_index() == 0 {
                egui::Popup::open_id(ctx, popup_id());
                egui::Popup::new(
                    popup_id(),
                    ctx.clone(),
                    egui::Rect::from_min_size(pos2(10.0, 10.0), vec2(8.0, 8.0)),
                    egui::LayerId::new(egui::Order::Background, egui::Id::unique("test-owner")),
                )
                .open_memory(None)
                .show(|ui| {
                    ui.label("menu");
                });
                ctx.request_discard("look again");
            }
        }
        Upper::Confirm => {
            egui::Modal::new(egui::Id::unique("test-confirm"))
                .backdrop_color(palette().OVERLAY)
                .frame(surface_frame(palette().SURFACE_RAISED))
                .show(ctx, |ui| {
                    ui.label("Close the window?");
                });
        }
        Upper::Popup | Upper::PopupInPass => {
            if what.get() == Upper::PopupInPass {
                egui::Popup::open_id(ctx, popup_id());
                what.set(Upper::Popup);
            }
            egui::Popup::new(
                popup_id(),
                ctx.clone(),
                egui::Rect::from_min_size(pos2(10.0, 10.0), vec2(8.0, 8.0)),
                egui::LayerId::new(egui::Order::Background, egui::Id::unique("test-owner")),
            )
            .open_memory(None)
            .show(|ui| {
                ui.label("menu");
            });
        }
    })
}

/// The window draws `upper` in the frames the test chooses, after the conversation or before.
fn with_upper(after: bool) -> (Harness<'static, LiveState>, Rc<Cell<Upper>>) {
    let mut harness = enlarged(LiveStage::Live);
    let what = Rc::new(Cell::new(Upper::Nothing));
    if after {
        harness.state_mut().after = Some(upper_ui(what.clone()));
    } else {
        harness.state_mut().before = Some(upper_ui(what.clone()));
    }
    (harness, what)
}

// Given: an enlarged page, and the stop dialog that appears in the very frame Escape is pressed
//        (drawn after the modal, or before it)
// Then: Escape does not close the modal, in that frame or in the next; once the dialog is gone
//       Escape closes it again
#[test]
fn a_dialog_that_first_appears_in_the_frame_of_escape_takes_the_escape() {
    for after in [true, false] {
        let (mut harness, what) = with_upper(after);
        what.set(Upper::Confirm);
        escape(&harness);
        let seen = frame(&mut harness);
        let next = frame(&mut harness);
        assert_eq!(shrinks(&seen) + shrinks(&next), 0, "after={after}");
        assert_eq!(escapes(&next), 0);
        assert_eq!(shrinks(&frame(&mut harness)), 0);
        escape(&harness);
        let seen = frame(&mut harness);
        let next = frame(&mut harness);
        assert_eq!(
            shrinks(&seen) + shrinks(&next),
            0,
            "after={after}: the dialog is still there"
        );
        what.set(Upper::Nothing);
        frame(&mut harness);
        escape(&harness);
        frame(&mut harness);
        assert_eq!(
            shrinks(&frame(&mut harness)),
            1,
            "after={after}: it works again"
        );
    }
}

// Given: the same dialog, appearing in the frame the page is clicked
// Then: the page is not pressed or released by that click, and does not keep the keyboard
#[test]
fn a_dialog_that_first_appears_in_the_frame_of_a_click_takes_the_click() {
    for after in [true, false] {
        let (mut harness, what) = with_upper(after);
        let at = page_center(&harness);
        harness.hover_at(at);
        frame(&mut harness);
        pointer(&harness, at, true);
        let pressed = frame(&mut harness);
        pointer(&harness, at, false);
        what.set(Upper::Confirm);
        let released = frame(&mut harness);
        let next = frame(&mut harness);
        assert_eq!(presses(&pressed), 0);
        assert_eq!(releases(&released) + releases(&next), 0, "after={after}");
        assert!(!inline_page_has_focus(&harness.ctx), "after={after}");
    }
}

// Given: a popup that appears in the frame Escape is pressed and is closed by it in the same
//        pass, and a popup that was open and is closed by that Escape
// Then: in both the modal is not closed by that Escape
#[test]
fn a_popup_that_the_escape_closes_takes_the_escape() {
    for opened_before in [false, true] {
        let (mut harness, what) = with_upper(true);
        if opened_before {
            what.set(Upper::Popup);
            egui::Popup::open_id(&harness.ctx, popup_id());
            frame(&mut harness);
        } else {
            what.set(Upper::PopupInPass);
        }
        escape(&harness);
        let seen = frame(&mut harness);
        let next = frame(&mut harness);
        assert!(
            !egui::Popup::is_any_open(&harness.ctx),
            "the popup was closed by the escape"
        );
        assert_eq!(
            shrinks(&seen) + shrinks(&next),
            0,
            "opened_before={opened_before}"
        );
        what.set(Upper::Nothing);
        escape(&harness);
        frame(&mut harness);
        assert_eq!(shrinks(&frame(&mut harness)), 1, "it works again");
    }
}

// Given: a close and an Open again pressed in a frame in which the dialog appears
// Then: neither reaches the feature
#[test]
fn a_dialog_that_first_appears_takes_the_buttons_of_the_modal_too() {
    let (mut harness, what) = with_upper(true);
    let close = harness.get_by_label("Close enlarged view").rect().center();
    harness.hover_at(close);
    frame(&mut harness);
    pointer(&harness, close, true);
    frame(&mut harness);
    pointer(&harness, close, false);
    what.set(Upper::Confirm);
    let seen = frame(&mut harness);
    let next = frame(&mut harness);
    assert_eq!(shrinks(&seen) + shrinks(&next), 0);

    let (mut harness, what) = {
        let mut harness = enlarged(LiveStage::Lost("gone".to_owned()));
        let what = Rc::new(Cell::new(Upper::Nothing));
        harness.state_mut().after = Some(upper_ui(what.clone()));
        (harness, what)
    };
    let again = harness.get_by_label(REOPEN_LABEL).rect().center();
    harness.hover_at(again);
    frame(&mut harness);
    pointer(&harness, again, true);
    frame(&mut harness);
    pointer(&harness, again, false);
    what.set(Upper::Confirm);
    let seen = frame(&mut harness);
    let next = frame(&mut harness);
    assert_eq!(reopens(&seen) + reopens(&next), 0);
}

// Given: a press recorded in a frame
// When: the page that was enlarged is another by the next frame, or the modal was not drawn in
//       between
// Then: the press reaches no page, and the page does not keep the keyboard
#[test]
fn what_was_recorded_is_used_only_for_the_page_and_the_frame_it_was_recorded_for() {
    let mut harness = enlarged(LiveStage::Live);
    let at = page_center(&harness);
    harness.hover_at(at);
    frame(&mut harness);
    pointer(&harness, at, true);
    frame(&mut harness);
    pointer(&harness, at, false);
    let released = frame(&mut harness);
    assert_eq!(releases(&released), 0);
    harness.state_mut().epoch = 6;
    let next = frame(&mut harness);
    assert_eq!(
        releases(&next) + presses(&next),
        0,
        "another page: {next:?}"
    );
    assert!(!inline_page_has_focus(&harness.ctx));

    let mut harness = enlarged(LiveStage::Live);
    let at = page_center(&harness);
    harness.hover_at(at);
    frame(&mut harness);
    pointer(&harness, at, true);
    frame(&mut harness);
    pointer(&harness, at, false);
    frame(&mut harness);
    harness.state_mut().enlarged = false;
    frame(&mut harness);
    harness.state_mut().enlarged = true;
    let back = frame(&mut harness);
    let after = frame(&mut harness);
    assert_eq!(releases(&back) + releases(&after), 0, "{back:?}");
}

// Given: the page has the keyboard, and the conversation behind the modal is measured anew (a
//        pass is to be thrown away and drawn again, as when the composer's draft wraps differently)
// When: a key is typed and Escape is pressed in such a frame
// Then: the page keeps the keyboard, gets both once, and the modal is not closed by the Escape
#[test]
fn a_pass_that_is_drawn_again_does_not_take_the_keyboard_from_the_page() {
    let mut harness = enlarged(LiveStage::Live);
    let again = Rc::new(Cell::new(false));
    let flag = again.clone();
    harness.state_mut().before = Some(Box::new(move |ctx| {
        if flag.get() && ctx.current_pass_index() == 0 {
            ctx.request_discard("the composer was measured anew");
        }
    }));
    let at = page_center(&harness);
    tap(&mut harness, at);
    assert!(inline_page_has_focus(&harness.ctx));

    again.set(true);
    harness.event(Event::Text("x".to_owned()));
    let typed = frame(&mut harness);
    assert_eq!(declared_of(&typed).len(), 2, "two passes: {typed:?}");
    assert!(inline_page_has_focus(&harness.ctx), "the keyboard stayed");
    escape(&harness);
    let seen = frame(&mut harness);
    assert!(inline_page_has_focus(&harness.ctx), "the keyboard stayed");
    again.set(false);
    let next = frame(&mut harness);
    let mut said = typed;
    said.extend(seen);
    said.extend(next);
    said.extend(frame(&mut harness));
    assert_eq!(shrinks(&said), 0, "Escape went to the page: {said:?}");
    assert_eq!(escapes(&said), 1, "{said:?}");
    assert_eq!(
        page_events(
            &said,
            |event| matches!(event, Event::Text(text) if text == "x")
        ),
        1,
        "{said:?}"
    );
}

// Given: a title far longer than the window is wide, in a window of the least width
// Then: the close button is in the window and the modal, the title is cut short, and pressing
//       the button closes the modal
#[test]
fn a_long_title_is_cut_short_and_the_close_button_stays() {
    let title = "A report of the login redirect with every case the handler was run against, the \
                 sessions it kept and the ones it dropped, as the agent describes it";
    let size = egui::vec2(
        crate::window::MIN_INNER_SIZE[0],
        crate::window::MIN_INNER_SIZE[1],
    );
    let row = vec![card(
        "r",
        7,
        "thr",
        serde_json::json!([artifact(1, title, "text/html", None)]),
    )];
    let mut harness = live_harness(row, size);
    let state = harness.state_mut();
    state.live = Some(Live {
        card: key(7, 0),
        stage: LiveStage::Live,
        frame: None,
        still: None,
    });
    state.enlarged = true;
    state.epoch = 5;
    harness.run_steps(4);
    signals(&mut harness);
    let content = harness.ctx.content_rect();
    let close = harness.get_by_label("Close enlarged view").rect();
    let modal = harness
        .ctx
        .memory(|memory| memory.area_rect(modal_id()))
        .expect("the modal is shown");
    assert!(
        content.contains_rect(close) && modal.contains_rect(close),
        "{close:?} in {modal:?} in {content:?}"
    );
    if let Some(dir) = std::env::var_os("EVORCH_ENLARGED_CAPTURE") {
        harness
            .render()
            .unwrap()
            .save(std::path::PathBuf::from(dir).join("long-title.png"))
            .unwrap();
    }
    let default_app = harness
        .get_by_label(&format!("Open {title} in default app"))
        .rect();
    assert!(
        content.contains_rect(default_app)
            && modal.contains_rect(default_app)
            && default_app.right() <= close.left(),
        "{default_app:?} beside {close:?}"
    );
    let hint = harness.get_by_label("Esc to close").rect();
    assert!(
        !hint.intersects(close) && hint.right() <= default_app.left(),
        "{hint:?} / {default_app:?}"
    );
    let (seen, next) = tap(&mut harness, close.center());
    assert_eq!(shrinks(&seen), 0);
    assert_eq!(shrinks(&next), 1, "the button works");
}

// Given: a popup that appears in the first pass of the frame in which Escape is pressed, is
//        closed by it there, and is not drawn again in the pass that follows
// Then: the Escape does not close the modal: that the popup was there is not forgotten
#[test]
fn a_popup_that_is_there_in_the_first_pass_only_takes_the_escape() {
    let (mut harness, what) = with_upper(true);
    what.set(Upper::PopupInFirstPass);
    escape(&harness);
    let seen = frame(&mut harness);
    assert_eq!(declared_of(&seen).len(), 2, "two passes: {seen:?}");
    assert!(!egui::Popup::is_any_open(&harness.ctx));
    what.set(Upper::Nothing);
    let next = frame(&mut harness);
    assert_eq!(shrinks(&seen) + shrinks(&next), 0);
    escape(&harness);
    frame(&mut harness);
    assert_eq!(shrinks(&frame(&mut harness)), 1, "it works again");
}

/// The requests for the default app that the frames so far made and nobody has taken.
fn default_app_requests(harness: &Harness<'_, LiveState>) -> usize {
    harness
        .state()
        .state
        .effects
        .iter()
        .filter(|effect| matches!(effect, Effect::OpenInDefaultApp(_)))
        .count()
}

// Given: an enlarged page in each stage
// Then: the header has "Open in default app" beside the close button, and nothing else in the
//       modal offers it
// When: it is pressed
// Then: the request for that page leaves in the frame after the one that saw the press, once
#[test]
fn the_header_opens_the_page_in_the_default_app_in_the_next_frame_and_once() {
    for stage in [
        LiveStage::Live,
        LiveStage::Loading,
        LiveStage::Lost("gone".to_owned()),
        LiveStage::Unavailable("no".to_owned()),
    ] {
        let mut harness = enlarged(stage);
        harness.state_mut().state.effects.clear();
        let button = harness.get_by_label("Open Report in default app").rect();
        let close = harness.get_by_label("Close enlarged view").rect();
        assert!(button.right() <= close.left() && !button.intersects(close));
        assert_eq!(harness.query_all_by_label("Open in default app").count(), 0);

        let at = button.center();
        harness.hover_at(at);
        frame(&mut harness);
        pointer(&harness, at, true);
        frame(&mut harness);
        pointer(&harness, at, false);
        let seen = frame(&mut harness);
        assert_eq!(shrinks(&seen), 0);
        assert_eq!(
            default_app_requests(&harness),
            0,
            "not in the frame that saw it"
        );
        frame(&mut harness);
        assert_eq!(default_app_requests(&harness), 1);
        frame(&mut harness);
        assert_eq!(default_app_requests(&harness), 1, "once");
        let asked = in_default_app(&mut harness.state_mut().state);
        assert_eq!(asked[0].reference, reference(1));
        assert!(
            harness.query_by_label("Report (enlarged)").is_some(),
            "the modal stays"
        );
    }
}

// Given: a dialog that first appears in the frame in which the header's button is pressed
// Then: the press reaches nothing below it
#[test]
fn a_dialog_that_first_appears_takes_the_default_app_button_too() {
    for after in [true, false] {
        let (mut harness, what) = with_upper(after);
        harness.state_mut().state.effects.clear();
        let button = harness
            .get_by_label("Open Report in default app")
            .rect()
            .center();
        harness.hover_at(button);
        frame(&mut harness);
        pointer(&harness, button, true);
        frame(&mut harness);
        pointer(&harness, button, false);
        what.set(Upper::Confirm);
        frame(&mut harness);
        frame(&mut harness);
        assert_eq!(default_app_requests(&harness), 0, "after = {after}");
    }
}
