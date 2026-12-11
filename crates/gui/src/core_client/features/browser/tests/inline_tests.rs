//! The live page of the conversation, driven the way the window drives it: one composition pass
//! at a time with the real dock pass, the cards' side said by hand (what a card would
//! declare in a frame, which card was pressed), the connection and the helper played through
//! the owner's mailbox. Completion is awaited through the passes and the mailbox, never through
//! sleeps; time is the test's own clock.
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use egui::{Event, Key, Modifiers, PointerButton, Rect, pos2, vec2};
use egui_kittest::{Harness, kittest::Queryable};
use renderer_ipc::{Viewport as RendererViewport, ids::TabId};

use super::{
    flow::{CAPS, PAGE, artifact, frame_arc, selection},
    *,
};
use crate::core_client::{
    card_snapshots::CardBoard,
    inline_live::{CardKey, Declared, InlineSignal, PageSurface, Stage},
    local_preview::fake::Served,
};

const SIZE: egui::Vec2 = egui::vec2(640.0, 480.0);
const CARD: RendererViewport = RendererViewport {
    width: 640,
    height: 360,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    /// The Browser tab is drawn before the conversation's step of the pass.
    BrowserFirst,
    BrowserAfter,
    /// Only the conversation is on screen.
    NoBrowser,
}

struct State {
    features: Features,
    cache: Cache,
    selection: Selection,
    /// What the conversation says once, in the next pass.
    say: Vec<InlineSignal>,
    /// What the live card says in every pass, and the events that go with the next one.
    declare: Option<Declared>,
    order: Order,
    frames: Vec<FeatureFrame>,
    /// The card that was the live page when the conversation was drawn, per pass.
    given: Vec<Option<CardKey>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Asked {
    Open {
        tab: TabId,
        viewport: RendererViewport,
    },
    Visible {
        tab: TabId,
        on: bool,
    },
    Resize {
        tab: TabId,
        viewport: RendererViewport,
    },
    Closing(TabId),
}

struct Rig {
    harness: Harness<'static, State>,
    clock: Arc<Mutex<Instant>>,
    hold_open: bool,
    hold_close: bool,
    asked: Vec<Asked>,
    inputs: Vec<Input>,
    serial: u64,
}

fn card(item: usize) -> CardKey {
    CardKey {
        run: "run-1".to_owned(),
        index: 1,
        item,
    }
}

fn declared(item: usize, visible: bool, focused: bool) -> Declared {
    Declared {
        card: card(item),
        visible,
        focused,
        surface: Some(PageSurface {
            rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(640.0, 360.0)),
            hovered: focused,
            time: 1.0,
            hover_pos: None,
        }),
        events: Vec::new(),
        viewport: CARD.into(),
    }
}

fn activate(item: usize, n: u64) -> InlineSignal {
    InlineSignal::Activate {
        card: card(item),
        artifact: artifact(n),
        viewport: CARD.into(),
    }
}

fn click_at(x: f32, y: f32, pressed: bool) -> Event {
    Event::PointerButton {
        pos: pos2(x, y),
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

fn key(key: Key, pressed: bool) -> Event {
    Event::Key {
        key,
        physical_key: Some(key),
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

impl Rig {
    fn new(order: Order) -> Self {
        let clock = Arc::new(Mutex::new(Instant::now()));
        let mut browser = {
            let clock = clock.clone();
            BrowserFeature::with_clock(Clock::from_fn(move || *clock.lock().unwrap()))
        };
        browser.attach_test_preview(LocalPreview::detached());
        browser.repaint = Some(Arc::new(|| {}));
        Feature::reset(&mut browser);
        let state = State {
            features: Features {
                features: vec![Box::new(browser)],
                data: DataInbox::default(),
                selection: None,
                expanded: Default::default(),
                pins: Default::default(),
                pending_pages: Default::default(),
            },
            cache: Cache::default(),
            selection: selection("t"),
            say: Vec::new(),
            declare: None,
            order,
            frames: Vec::new(),
            given: Vec::new(),
        };
        let harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(SIZE)
            .build_ui_state(Self::pass_of, state);
        Self {
            harness,
            clock,
            hold_open: false,
            hold_close: false,
            asked: Vec::new(),
            inputs: Vec::new(),
            serial: 0,
        }
    }

    /// One composition pass of the window: the Browser tab where `order` puts it, the
    /// conversation's step (the live page's frame in, what the cards read, what they said), and
    /// the end of the pass.
    fn pass_of(ui: &mut egui::Ui, st: &mut State) {
        let view = FeatureView {
            reads_held: false,
            connected: true,
            capabilities: &CAPS,
            cache: &st.cache,
            selection: &st.selection,
        };
        let mut pass = st.features.begin_dock_pass(false, view);
        if st.order == Order::BrowserFirst {
            pass.render_tab(FeatureId::Browser, ui);
        }
        pass.inline_begin(ui.ctx());
        st.given
            .push(pass.browser_inline().map(|live| live.card.clone()));
        let mut signals = std::mem::take(&mut st.say);
        if let Some(declared) = &mut st.declare {
            signals.push(InlineSignal::Declared(Box::new(declared.clone())));
            declared.events.clear();
        }
        pass.inline_end(signals);
        if st.order == Order::BrowserAfter {
            pass.render_tab(FeatureId::Browser, ui);
        }
        st.frames.push(pass.finish(ui));
    }

    fn browser<T>(&mut self, f: impl FnOnce(&mut BrowserFeature) -> T) -> T {
        f(self
            .harness
            .state_mut()
            .features
            .browser_mut()
            .expect("the browser feature"))
    }

    fn board(&mut self) -> CardBoard {
        self.harness.state().cache.card_snapshots.handle()
    }

    /// The connection's side of a pass: a page read is answered with the page.
    fn serve(&mut self) -> bool {
        let mut busy = false;
        for frame in std::mem::take(&mut self.harness.state_mut().frames) {
            for action in frame.html {
                busy = true;
                if let HtmlAction::Read(scope, artifact) = action {
                    self.harness
                        .state_mut()
                        .features
                        .html_read(scope, Ok((artifact, PAGE.as_bytes().to_vec())));
                }
            }
        }
        busy
    }

    /// The helper's side: what the owner asks, in order, and the frame a shown tab streams.
    fn play(&mut self) -> bool {
        let mut did = false;
        loop {
            let (hold_open, hold_close) = (self.hold_open, self.hold_close);
            let Some(served) = self.browser(|f| {
                f.test_preview()
                    .and_then(|local| local.serve_next_with(hold_open, hold_close))
            }) else {
                return did;
            };
            did = true;
            match served {
                Served::Open { tab, viewport, .. } => {
                    self.asked.push(Asked::Open { tab, viewport })
                }
                Served::Streaming { tab, enabled } => {
                    self.asked.push(Asked::Visible { tab, on: enabled });
                    if enabled {
                        self.serial += 1;
                        let size = RendererViewport {
                            width: 8,
                            height: 4,
                        };
                        let frame = frame_arc(size, tab, self.serial);
                        self.browser(|f| f.test_preview().unwrap().publish(tab, frame));
                    }
                }
                Served::Resize { tab, viewport } => {
                    self.asked.push(Asked::Resize { tab, viewport })
                }
                Served::Input { input } => self.inputs.push(input),
                Served::Closing { tab } => self.asked.push(Asked::Closing(tab)),
                Served::Close | Served::Action { .. } | Served::Snapshot { .. } => {}
            }
        }
    }

    /// Passes and the two sides' turns until nothing more is asked or done.
    fn settle(&mut self) {
        for _ in 0..60 {
            self.harness.run_steps(1);
            let busy = self.serve() | self.play();
            if !busy {
                return;
            }
        }
        panic!("the window kept asking");
    }

    /// A still picture of `item` is pressed (it becomes the live page of `artifact(n)`) and the
    /// card that is the page from now on says so every pass.
    fn press(&mut self, item: usize, n: u64, visible: bool, focused: bool) {
        let state = self.harness.state_mut();
        state.say.push(activate(item, n));
        state.declare = Some(declared(item, visible, focused));
        self.settle();
    }

    fn declare(&mut self, declared: Option<Declared>) {
        self.harness.state_mut().declare = declared;
        self.settle();
    }

    fn events(&mut self, events: Vec<Event>) {
        self.harness
            .state_mut()
            .declare
            .as_mut()
            .expect("a live card declares")
            .events = events;
        self.settle();
    }

    fn open_pane(&mut self, n: u64) {
        self.browser(|f| f.open_preview(artifact(n)));
        self.settle();
    }

    fn opens(&self) -> Vec<TabId> {
        self.asked
            .iter()
            .filter_map(|asked| match asked {
                Asked::Open { tab, .. } => Some(*tab),
                _ => None,
            })
            .collect()
    }

    fn visible_toggles(&self) -> Vec<bool> {
        self.asked
            .iter()
            .filter_map(|asked| match asked {
                Asked::Visible { on, .. } => Some(*on),
                _ => None,
            })
            .collect()
    }

    fn stage(&mut self) -> Option<String> {
        self.browser(|f| {
            f.inline_view().map(|view| match view.stage {
                Stage::Loading => "loading".to_owned(),
                Stage::Live => "live".to_owned(),
                Stage::Lost(why) => format!("lost: {why}"),
                Stage::Unavailable(why) => format!("unavailable: {why}"),
            })
        })
    }

    fn live_card(&mut self) -> Option<CardKey> {
        self.browser(|f| f.inline_view().map(|view| view.card.clone()))
    }

    fn panes(&mut self) -> usize {
        self.browser(|f| f.previews.len() - usize::from(f.inline.is_some()))
    }

    fn close_done(&mut self, tab: TabId) {
        self.browser(|f| f.test_preview().unwrap().close_done(tab));
    }
}

/// Whether the last pass asked egui to repaint from the end of the dock pass (the only place
/// that asks for the time a resize that had to wait can go).
fn asks_to_come_back(rig: &mut Rig) -> bool {
    rig.harness
        .ctx
        .repaint_causes()
        .iter()
        .any(|cause| cause.file.ends_with("features/mod.rs"))
}

fn picture() -> egui::ColorImage {
    egui::ColorImage::filled([4, 2], egui::Color32::RED)
}

/// A picture of `artifact(n)` on `board`, uploaded as a card that drew it would have.
fn put_picture(rig: &mut Rig, board: &CardBoard, n: u64) -> egui::TextureHandle {
    assert!(board.ready(&artifact(n), picture(), &[]));
    board.view(&rig.harness.ctx, &artifact(n));
    board.texture(&artifact(n)).expect("uploaded")
}

// Given: three pane previews and a live page A, all open
// When: another card B is pressed while the helper has not yet confirmed the close of A
// Then: B's page is read and held, no Open is sent (it would be refused, and A's close would
//       have been for nothing), B shows as loading and not as a failure, and once the helper
//       confirms the close B is opened; the pane still has three previews
#[test]
fn a_new_live_page_waits_for_the_close_of_the_one_it_replaces() {
    let mut rig = Rig::new(Order::BrowserAfter);
    for n in 1..=3 {
        rig.open_pane(n);
    }
    rig.press(0, 10, true, false);
    assert_eq!(rig.opens().len(), 4);
    assert_eq!(rig.stage().as_deref(), Some("live"));
    let first = rig.opens()[3];

    rig.hold_close = true;
    rig.press(1, 11, true, false);
    assert!(rig.asked.contains(&Asked::Closing(first)));
    assert_eq!(
        rig.opens().len(),
        4,
        "no Open while the place is held by a close"
    );
    assert_eq!(rig.live_card(), Some(card(1)));
    assert_eq!(rig.stage().as_deref(), Some("loading"));
    assert_eq!(rig.panes(), 3);

    rig.hold_close = false;
    rig.close_done(first);
    rig.settle();
    assert_eq!(rig.opens().len(), 5);
    assert_eq!(rig.stage().as_deref(), Some("live"));
    assert_eq!(rig.panes(), 3);
}

// Given: the same state
// When: a pane Open of another artifact C arrives
// Then: the live page ends at once, C waits for the close the same way and is opened after it,
//       the pane has four previews, no "up to four" notice, and no live page
#[test]
fn a_pane_open_after_the_live_page_ends_it_and_waits_for_its_close() {
    let mut rig = Rig::new(Order::BrowserAfter);
    for n in 1..=3 {
        rig.open_pane(n);
    }
    rig.press(0, 10, true, false);
    let first = rig.opens()[3];

    rig.hold_close = true;
    rig.open_pane(20);
    assert!(rig.asked.contains(&Asked::Closing(first)));
    assert!(rig.live_card().is_none());
    assert_eq!(rig.opens().len(), 4, "C waits for the close");
    assert_eq!(rig.panes(), 4);
    assert!(rig.browser(|f| f.notice.clone()).is_none());

    rig.hold_close = false;
    rig.close_done(first);
    rig.settle();
    assert_eq!(rig.opens().len(), 5);
    assert_eq!(rig.panes(), 4);
}

// Given: four pane previews and no live page
// When: a still picture is pressed
// Then: nothing is opened, the card says why, and the previews are as they were
#[test]
fn with_four_panes_open_the_card_says_why_it_cannot_be_live() {
    let mut rig = Rig::new(Order::BrowserAfter);
    for n in 1..=4 {
        rig.open_pane(n);
    }
    rig.press(0, 10, true, false);
    let stage = rig
        .stage()
        .expect("the card is the live page, as a failure");
    assert!(
        stage.starts_with("lost:") && stage.contains("Close one"),
        "{stage}"
    );
    assert_eq!(rig.opens().len(), 4);
    assert_eq!(rig.panes(), 4);
}

// Given: a window with no renderer
// When: a still picture is made the live page
// Then: the card is told why, as the pane would be
#[test]
fn without_a_renderer_the_live_card_says_why() {
    let mut rig = Rig::new(Order::NoBrowser);
    rig.browser(|f| f.local = Local::Unconfigured);
    rig.press(0, 10, true, false);
    let stage = rig.stage().unwrap();
    assert!(stage.starts_with("unavailable:"), "{stage}");
}

// Given: a live page shown for the first time
// Then: it opens at the size of the card that was pressed (not the pane's size), and the first
//       frame is on screen through the conversation's step alone, with no Browser tab drawn
// When: the card's size changes, twice within the least time between resizes
// Then: the first change is sent, the second waits (a repaint is asked for), and goes out in
//       the next pass once the time has passed, without any input or frame
#[test]
fn the_live_page_opens_at_its_cards_size_and_follows_it_in_the_background() {
    let mut rig = Rig::new(Order::NoBrowser);
    let size = RendererViewport {
        width: 700,
        height: 300,
    };
    rig.harness.state_mut().say.push(InlineSignal::Activate {
        card: card(0),
        artifact: artifact(10),
        viewport: size.into(),
    });
    let mut first = declared(0, true, false);
    first.viewport = size.into();
    rig.declare(Some(first));
    assert!(matches!(
        rig.asked.iter().find(|a| matches!(a, Asked::Open { .. })),
        Some(Asked::Open { viewport, .. }) if *viewport == size
    ));
    assert_eq!(rig.stage().as_deref(), Some("live"));
    assert_eq!(
        rig.browser(|f| f.frames_shown()),
        1,
        "the first frame is on screen"
    );
    assert!(rig.browser(|f| f.inline_view().unwrap().frame.is_some()));

    let resizes = |rig: &Rig| {
        rig.asked
            .iter()
            .filter(|a| matches!(a, Asked::Resize { .. }))
            .count()
    };
    let mut wider = declared(0, true, false);
    wider.viewport = RendererViewport {
        width: 500,
        height: 200,
    }
    .into();
    rig.declare(Some(wider));
    assert_eq!(resizes(&rig), 1);
    assert!(matches!(
        rig.asked.last(),
        Some(Asked::Resize { viewport, .. }) if viewport.width == 500
    ));

    let mut narrower = declared(0, true, false);
    narrower.viewport = RendererViewport {
        width: 400,
        height: 200,
    }
    .into();
    assert!(
        !asks_to_come_back(&mut rig),
        "nothing waits in a steady state"
    );
    rig.declare(Some(narrower));
    assert_eq!(resizes(&rig), 1, "within the interval it waits");
    rig.harness.run_steps(2);
    assert!(
        asks_to_come_back(&mut rig),
        "the end of the pass asks for a repaint for the time it can go"
    );

    *rig.clock.lock().unwrap() += RESIZE_INTERVAL;
    rig.harness.run_steps(1);
    rig.play();
    assert_eq!(resizes(&rig), 2);
    assert!(matches!(
        rig.asked.last(),
        Some(Asked::Resize { viewport, .. }) if viewport.width == 400
    ));
    rig.harness.run_steps(2);
    assert!(!asks_to_come_back(&mut rig));
}

// Given: a live page and the Browser tab drawn beside it
// When: a frame is published
// Then: exactly one more frame is shown (the conversation's step takes it in, the Browser tab
//       does not), and the pane lists no tab for the page
#[test]
fn a_frame_is_taken_in_once_and_the_pane_lists_no_tab_for_the_page() {
    for order in [Order::BrowserFirst, Order::BrowserAfter] {
        let mut rig = Rig::new(order);
        rig.press(0, 10, true, false);
        let shown = rig.browser(|f| f.frames_shown());
        assert_eq!(shown, 1);
        let tab = rig.opens()[0];
        let frame = frame_arc(
            RendererViewport {
                width: 8,
                height: 4,
            },
            tab,
            99,
        );
        rig.browser(|f| f.test_preview().unwrap().publish(tab, frame));
        rig.harness.run_steps(1);
        assert_eq!(rig.browser(|f| f.frames_shown()), shown + 1);
        assert!(
            rig.harness.query_by_label_contains("Close ").is_none(),
            "no tab to close"
        );
        rig.harness.get_by_label(
            "No preview is open. A preview appears here when you open one from Artifacts.",
        );
    }
}

// Given: a live page that is in view
// When: the card scrolls out of view, then back, in one pass each, with the Browser tab drawn
//       before the conversation, after it, or not at all
// Then: the helper is told to stop in the pass that said so, and to stream again in the pass
//       that said so, with no frame and no other input between
#[test]
fn a_page_scrolled_out_of_view_stops_in_the_same_pass_whichever_area_is_drawn_first() {
    for order in [Order::BrowserFirst, Order::BrowserAfter, Order::NoBrowser] {
        let mut rig = Rig::new(order);
        rig.press(0, 10, true, false);
        assert_eq!(rig.visible_toggles(), vec![true]);
        rig.harness.state_mut().declare = Some(declared(0, false, false));
        rig.harness.run_steps(1);
        rig.play();
        assert_eq!(rig.visible_toggles(), vec![true, false]);
        rig.harness.state_mut().declare = Some(declared(0, true, false));
        rig.harness.run_steps(1);
        rig.play();
        assert_eq!(rig.visible_toggles(), vec![true, false, true]);
    }
}

// Given: a page the person is typing into, with a key and the mouse button held
// When: the card scrolls out of view, or the conversation is no longer drawn
// Then: the helper gets the key's release and the button's release (none of them dropped), the
//       page is hidden, and in the second case an open composition is emptied
#[test]
fn what_is_held_is_released_when_the_page_goes_out_of_view_or_is_not_drawn() {
    for drawn in [true, false] {
        let mut rig = Rig::new(Order::BrowserAfter);
        rig.press(0, 10, true, true);
        let mut held = vec![click_at(10.0, 10.0, true), key(Key::A, true)];
        if !drawn {
            held.push(Event::Ime(egui::ImeEvent::Preedit {
                text: "にほ".to_owned(),
                active_range_chars: None,
            }));
        }
        rig.events(held);
        assert!(rig.inputs.iter().any(|i| matches!(i, Input::Press { .. })));
        assert!(
            rig.inputs
                .iter()
                .any(|i| matches!(i, Input::KeyDown { .. }))
        );
        rig.inputs.clear();

        if drawn {
            rig.declare(Some(declared(0, false, true)));
        } else {
            rig.declare(None);
        }
        assert!(
            rig.inputs
                .iter()
                .any(|i| matches!(i, Input::Release { .. }))
        );
        assert!(rig.inputs.iter().any(|i| matches!(i, Input::KeyUp { .. })));
        if !drawn {
            assert!(
                rig.inputs
                    .iter()
                    .any(|i| matches!(i, Input::ImeSet { text, .. } if text.is_empty()))
            );
        }
        assert_eq!(rig.visible_toggles().last(), Some(&false));
        assert_eq!(rig.browser(|f| f.previews[0].input.dropped()), 0);
    }
}

// Given: a page that is still opening, and a person who clicks and types on its frame
// When: the page opens
// Then: nothing they did before reaches it; what they do after does
#[test]
fn what_was_done_while_the_page_was_opening_is_not_kept_for_it() {
    let mut rig = Rig::new(Order::BrowserAfter);
    rig.hold_open = true;
    rig.press(0, 10, true, true);
    assert_eq!(rig.stage().as_deref(), Some("loading"));
    rig.events(vec![click_at(10.0, 10.0, true), key(Key::A, true)]);
    assert!(rig.inputs.is_empty());
    let tab = rig.opens()[0];
    rig.hold_open = false;
    rig.browser(|f| {
        f.test_preview().unwrap().open_ready(
            tab,
            RendererViewport {
                width: 640,
                height: 360,
            },
        )
    });
    rig.settle();
    assert_eq!(rig.stage().as_deref(), Some("live"));
    assert!(rig.inputs.is_empty(), "{:?}", rig.inputs);
    rig.events(vec![key(Key::B, true)]);
    assert!(matches!(rig.inputs.as_slice(), [Input::KeyDown { .. }, ..]));
}

// Given: a page the person has the keyboard on
// When: a paste arrives
// Then: nothing of it is forwarded
#[test]
fn a_paste_is_not_forwarded_to_the_live_page() {
    let mut rig = Rig::new(Order::NoBrowser);
    rig.press(0, 10, true, true);
    rig.events(vec![Event::Paste("secret".to_owned())]);
    assert!(rig.inputs.is_empty(), "{:?}", rig.inputs);
}

// Given: a live page held by item 1
// When: item 0, which shows the same artifact, speaks for the page (its declaration reaches the
//       feature), while the page's own card says it is out of view
// Then: nothing of item 0 is taken: the page is out of view and no input reaches it
#[test]
fn only_the_card_that_is_the_page_speaks_for_it() {
    let mut rig = Rig::new(Order::NoBrowser);
    rig.press(1, 10, true, true);
    assert_eq!(rig.live_card(), Some(card(1)));
    let mut other = declared(0, true, true);
    other.events = vec![click_at(10.0, 10.0, true)];
    rig.harness
        .state_mut()
        .say
        .push(InlineSignal::Declared(Box::new(other)));
    rig.declare(Some(declared(1, false, false)));
    assert_eq!(
        rig.visible_toggles().last(),
        Some(&false),
        "item 0 did not keep it in view"
    );
    assert!(rig.inputs.is_empty());
}

// Given: a live page held by item 1
// When: item 0, which shows the same artifact, is pressed
// Then: the page moves to item 0 (item 1 shows its still picture again), with one page only
#[test]
fn pressing_the_other_card_of_the_same_artifact_moves_the_page() {
    let mut rig = Rig::new(Order::NoBrowser);
    rig.press(1, 10, true, false);
    rig.press(0, 10, true, false);
    assert_eq!(rig.live_card(), Some(card(0)));
    assert_eq!(rig.browser(|f| f.previews.len()), 1);
    assert_eq!(rig.opens().len(), 2);
}

// Given: a live page whose picture the card showed (X), and sixteen other pictures that came
//        while it ran, which pushed it off the board
// When: another card is pressed
// Then: the first card draws X again, the very texture it showed before
#[test]
fn the_picture_a_card_showed_comes_back_when_its_page_ends() {
    let mut rig = Rig::new(Order::NoBrowser);
    let board = rig.board();
    let x = put_picture(&mut rig, &board, 10);
    rig.press(0, 10, true, false);
    for n in 100..116 {
        let _ = put_picture(&mut rig, &board, n);
    }
    assert!(!board.known(&artifact(10)), "pushed off by the others");
    rig.press(1, 11, true, false);
    assert_eq!(board.texture(&artifact(10)).unwrap().id(), x.id());
    assert!(board.pictures() <= crate::core_client::card_snapshots::MAX_PICTURES);
}

// Given: a live page, and the projection is replaced meanwhile (a new board)
// When: another card is pressed
// Then: the picture goes back to the board that is current, as a ready picture
#[test]
fn the_picture_goes_back_to_the_board_of_the_projection_now_shown() {
    let mut rig = Rig::new(Order::NoBrowser);
    let board = rig.board();
    let x = put_picture(&mut rig, &board, 10);
    rig.press(0, 10, true, false);
    rig.harness.state_mut().cache.card_snapshots = CardBoard::default();
    rig.press(1, 11, true, false);
    let now = rig.board();
    assert_eq!(now.texture(&artifact(10)).unwrap().id(), x.id());
}

// Given: a live page, a new board, and another card of the same page that took a new picture Y
// When: the live page ends
// Then: the picture the card showed before (X) is what both cards show, not Y
#[test]
fn the_picture_from_before_wins_over_one_taken_again_for_the_same_page() {
    let mut rig = Rig::new(Order::NoBrowser);
    let board = rig.board();
    let x = put_picture(&mut rig, &board, 10);
    rig.press(0, 10, true, false);
    rig.harness.state_mut().cache.card_snapshots = CardBoard::default();
    let board = rig.board();
    let y = put_picture(&mut rig, &board, 10);
    assert_ne!(x.id(), y.id());
    rig.press(1, 11, true, false);
    assert_eq!(rig.board().texture(&artifact(10)).unwrap().id(), x.id());
}

// Given: a full board whose every picture is in view, none of them the live page A's, and a card
//        B (a page in view, its picture the oldest) that is pressed
// When: A ends, and then another page C is pressed so that B ends
// Then: A shows X and B shows its own picture again (both the textures they had), the board never
//       holds more than sixteen and the page holds at most one picture besides
#[test]
fn a_card_pressed_over_a_full_board_keeps_its_own_picture_for_when_it_ends() {
    let mut rig = Rig::new(Order::NoBrowser);
    let board = rig.board();
    let x = put_picture(&mut rig, &board, 100);
    rig.press(0, 100, true, false);
    for n in 101..116 {
        let _ = put_picture(&mut rig, &board, n);
    }
    let _ = put_picture(&mut rig, &board, 120);
    let mut in_view: Vec<_> = (101..116).map(artifact).collect();
    in_view.push(artifact(120));
    assert!(!board.known(&artifact(100)));
    rig.browser(|f| f.want_snapshots(in_view.clone()));
    let y_b = board.texture(&artifact(101)).unwrap();

    rig.press(1, 101, true, false);
    assert_eq!(board.texture(&artifact(100)).unwrap().id(), x.id());
    assert!(!board.known(&artifact(101)), "B's own entry made the room");
    assert_eq!(
        board.pictures(),
        crate::core_client::card_snapshots::MAX_PICTURES
    );
    let still = rig.browser(|f| f.inline.as_ref().unwrap().still.as_ref().map(|t| t.id()));
    assert_eq!(still, Some(y_b.id()));

    in_view.push(artifact(100));
    rig.browser(|f| f.want_snapshots(in_view.clone()));
    rig.settle();
    rig.press(2, 102, true, false);
    assert_eq!(board.texture(&artifact(100)).unwrap().id(), x.id());
    assert_eq!(board.texture(&artifact(101)).unwrap().id(), y_b.id());
    assert!(board.pictures() <= crate::core_client::card_snapshots::MAX_PICTURES);
}

// Given: a picture put back for A, whose card is not yet drawn, and a full board whose other
//        pages are all in view
// When: a picture of another page is taken and arrives
// Then: it does not push A's picture out and waits; once A's card is drawn it can
#[test]
fn a_picture_put_back_is_not_pushed_out_before_its_card_is_drawn() {
    let mut rig = Rig::new(Order::NoBrowser);
    let board = rig.board();
    let x = put_picture(&mut rig, &board, 100);
    rig.press(0, 100, true, false);
    for n in 101..116 {
        let _ = put_picture(&mut rig, &board, n);
    }
    let others: Vec<_> = (101..116).map(artifact).collect();
    rig.browser(|f| f.want_snapshots(others));
    rig.press(1, 101, true, false);
    assert_eq!(board.texture(&artifact(100)).unwrap().id(), x.id());
    let shown: Vec<_> = (101..116).map(artifact).collect();
    assert!(!board.ready(&artifact(200), picture(), &shown));
    let mut in_view = shown.clone();
    in_view.push(artifact(100));
    rig.browser(|f| f.want_snapshots(in_view));
    rig.settle();
    assert!(board.ready(&artifact(200), picture(), &shown));
}

// Given: a live page
// When: an Open of the same artifact arrives (the card's Open button), or an Open of another page
// Then: the live page ends, the card gets its picture back, and the pane opens the page
#[test]
fn any_open_ends_the_live_page_and_gives_the_picture_back() {
    for same in [true, false] {
        let mut rig = Rig::new(Order::BrowserAfter);
        let board = rig.board();
        let x = put_picture(&mut rig, &board, 10);
        rig.press(0, 10, true, false);
        rig.browser(|f| f.open_preview(artifact(if same { 10 } else { 20 })));
        rig.settle();
        assert!(rig.live_card().is_none());
        assert_eq!(rig.panes(), 1);
        assert_eq!(board.texture(&artifact(10)).unwrap().id(), x.id());
        assert_eq!(rig.opens().len(), 2);
    }
}

// Given: a live page
// When: the conversation shown changes (the selection), with the Browser tab drawn first, after,
//       or not at all, and the pane takes an Open of the new conversation in that very pass
// Then: the page is closed, nothing of it is given to the conversation in that pass, the Browser
//       feature is told of the change once, and the Open is not closed by what follows
#[test]
fn a_change_of_the_selection_ends_the_live_page_once_whichever_area_is_drawn_first() {
    for order in [Order::BrowserFirst, Order::BrowserAfter, Order::NoBrowser] {
        let mut rig = Rig::new(order);
        rig.press(0, 10, true, false);
        let was = rig.browser(|f| f.selection);
        let mut opened = artifact(30);
        opened.thread = workbench_protocol::ids::ThreadId::new("u").unwrap();
        {
            let state = rig.harness.state_mut();
            state.selection = selection("u");
            state.cache = Cache::default();
        }
        rig.browser(|f| f.open_preview(opened.clone()));
        let before = rig.harness.state().given.len();
        rig.harness.run_steps(1);
        assert_eq!(
            rig.harness.state().given[before],
            None,
            "the card of the thread left is not the page in the new one"
        );
        assert_eq!(rig.browser(|f| f.selection), was + 1, "told once");
        assert!(rig.browser(|f| f.inline.is_none()));
        if order != Order::NoBrowser {
            assert_eq!(rig.panes(), 1, "the Open of the new conversation stays");
        }
    }
}

// Given: a live page
// When: "Stop live page" is pressed, and later the connection is lost
// Then: the first ends it and gives the picture back; the second leaves the card with the reason
//       and the picture, and nothing runs
#[test]
fn stop_gives_the_picture_back_and_a_disconnect_keeps_the_card_with_its_reason() {
    let mut rig = Rig::new(Order::NoBrowser);
    let board = rig.board();
    let x = put_picture(&mut rig, &board, 10);
    rig.press(0, 10, true, false);
    rig.harness.state_mut().say.push(InlineSignal::Stop);
    rig.settle();
    assert!(rig.live_card().is_none());
    assert_eq!(board.texture(&artifact(10)).unwrap().id(), x.id());

    rig.press(0, 10, true, false);
    rig.browser(Feature::disconnected);
    rig.harness.run_steps(1);
    let stage = rig.stage().unwrap();
    assert!(stage.starts_with("lost:"), "{stage}");
    assert!(rig.browser(|f| f.inline_view().unwrap().still.is_some()));
}

const MODAL: RendererViewport = RendererViewport {
    width: 900,
    height: 500,
};

fn enlarge(item: usize, n: u64) -> InlineSignal {
    InlineSignal::Enlarge {
        card: card(item),
        artifact: artifact(n),
        viewport: MODAL.into(),
    }
}

fn enlarged(rig: &mut Rig) -> Option<(bool, u64)> {
    rig.browser(|f| f.inline_view().map(|view| (view.enlarged, view.epoch)))
}

fn resizes(rig: &Rig) -> Vec<RendererViewport> {
    rig.asked
        .iter()
        .filter_map(|asked| match asked {
            Asked::Resize { viewport, .. } => Some(*viewport),
            _ => None,
        })
        .collect()
}

// Given: the live page of a card
// When: the card is enlarged and the modal declares the page at its own size
// Then: it is the same page (no second preview, nothing opened or read again), told the modal's
//       size once; shrinking it leaves it running in its card, which tells it the card's size
#[test]
fn enlarging_moves_the_running_page_and_shrinking_gives_it_back() {
    let mut rig = Rig::new(Order::NoBrowser);
    rig.press(0, 10, true, false);
    let (previews, opens) = (rig.browser(|f| f.previews.len()), rig.opens().len());
    let (_, first_epoch) = enlarged(&mut rig).unwrap();

    rig.harness.state_mut().say.push(enlarge(0, 10));
    let mut modal = declared(0, true, false);
    modal.viewport = MODAL.into();
    rig.declare(Some(modal));
    let (is_enlarged, epoch) = enlarged(&mut rig).unwrap();
    assert!(is_enlarged);
    assert_ne!(epoch, first_epoch, "an enlargement is another epoch");
    assert_eq!(
        rig.browser(|f| f.previews.len()),
        previews,
        "no second page"
    );
    assert_eq!(rig.opens().len(), opens, "nothing is opened again");
    assert_eq!(rig.stage().as_deref(), Some("live"));
    assert_eq!(resizes(&rig), vec![MODAL]);

    *rig.clock.lock().unwrap() += RESIZE_INTERVAL;
    rig.harness.state_mut().say.push(InlineSignal::Shrink);
    rig.declare(Some(declared(0, true, false)));
    assert_eq!(enlarged(&mut rig).map(|(on, _)| on), Some(false));
    assert_eq!(
        rig.live_card(),
        Some(card(0)),
        "it keeps running in its card"
    );
    assert_eq!(rig.stage().as_deref(), Some("live"));
    assert_eq!(rig.browser(|f| f.previews.len()), previews);
    assert_eq!(rig.opens().len(), opens);
    assert_eq!(resizes(&rig), vec![MODAL, CARD]);
}

// Given: a card that is a still picture, and then another that is the live page
// When: a still card is enlarged
// Then: its page is opened at the modal's size and is the page of the window; the live page that
//       was another card's ends there and gives its picture back
#[test]
fn enlarging_a_still_card_makes_it_the_page_and_ends_another() {
    let mut rig = Rig::new(Order::NoBrowser);
    let board = rig.board();
    let x = put_picture(&mut rig, &board, 10);
    rig.press(0, 10, true, false);

    rig.harness.state_mut().say.push(enlarge(1, 11));
    let mut modal = declared(1, true, false);
    modal.viewport = MODAL.into();
    rig.declare(Some(modal));
    assert_eq!(rig.live_card(), Some(card(1)));
    assert_eq!(enlarged(&mut rig).map(|(on, _)| on), Some(true));
    assert_eq!(rig.stage().as_deref(), Some("live"));
    assert!(matches!(
        rig.asked.iter().rev().find(|a| matches!(a, Asked::Open { .. })),
        Some(Asked::Open { viewport, .. }) if *viewport == MODAL
    ));
    assert_eq!(rig.panes(), 0, "no tab was made for it");
    assert_eq!(board.texture(&artifact(10)).unwrap().id(), x.id());
}

// Given: an enlarged page that was lost
// When: the modal is closed
// Then: there is no page left to keep running: the card shows its picture again
#[test]
fn closing_the_modal_of_a_lost_page_ends_it_in_the_card() {
    let mut rig = Rig::new(Order::NoBrowser);
    let board = rig.board();
    let x = put_picture(&mut rig, &board, 10);
    rig.press(0, 10, true, false);
    rig.harness.state_mut().say.push(enlarge(0, 10));
    rig.settle();
    rig.browser(Feature::disconnected);
    rig.harness.run_steps(1);
    assert!(rig.stage().unwrap().starts_with("lost:"));
    assert_eq!(enlarged(&mut rig).map(|(on, _)| on), Some(true));

    rig.harness.state_mut().say.push(InlineSignal::Shrink);
    rig.settle();
    assert!(rig.live_card().is_none());
    assert_eq!(board.texture(&artifact(10)).unwrap().id(), x.id());
}
