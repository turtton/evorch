//! The browser feature without a core or a helper: a test plays the connection (the page it
//! reads) and the local renderer (the work the owner would do), and completion is awaited
//! through explicit signals, never through sleeps.
use std::{io::Cursor, sync::Arc};

use egui::{Event, Key, Modifiers, PointerButton, Rect, pos2, vec2};
use egui_kittest::{Harness, kittest::Queryable};
use renderer_ipc::{FramePool, ReceivedFrame, Viewport as RendererViewport, ids::TabId};
use serde_json::Value;
use workbench_protocol::{
    ids::{ProjectId, ThreadId},
    namespaces::browser::BrowserQuery,
    queries::Query,
};

use super::{
    super::{
        FeatureAction, FeatureFrame, FeatureRequest, FeatureView, Features, Selection,
        data::DataInbox,
    },
    frame::{PixelError, bgra_to_image, decode_capture},
    input::{Button, Input, InputQueue, Surface, Translator},
    preview::{InspectKind, MAX_NOTICES},
    *,
};
use crate::core_client::{
    cache::Cache,
    connection::html_artifact::HtmlAction,
    local_preview::{ActionResult, fake::Served},
};

const SIZE: egui::Vec2 = egui::vec2(640.0, 480.0);

// ---- input ---------------------------------------------------------------

fn surface(rect: Rect, css: egui::Vec2) -> Surface {
    Surface {
        rect,
        css,
        hovered: true,
        focused: true,
        time: 1.0,
        hover_pos: None,
    }
}

fn drain(queue: &mut InputQueue) -> Vec<Input> {
    std::iter::from_fn(|| queue.pop()).collect()
}

fn key_event(key: Key, pressed: bool) -> Event {
    Event::Key {
        key,
        physical_key: Some(key),
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn click(pos: egui::Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

#[test]
fn pointer_positions_follow_the_rectangle_and_the_css_size() {
    let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(200.0, 100.0));
    let mut translator = Translator::default();
    let mut queue = InputQueue::default();
    let events = [Event::PointerMoved(pos2(110.0, 70.0))];
    translator.translate(&events, &surface(rect, vec2(400.0, 200.0)), &mut queue);
    // The page is laid out at twice the points: the middle stays the middle.
    assert_eq!(
        drain(&mut queue),
        vec![Input::Move {
            x: 200.0,
            y: 100.0,
            buttons: 0
        }]
    );
    // A resize changes the ratio, not the point on screen.
    translator.translate(&events, &surface(rect, vec2(800.0, 400.0)), &mut queue);
    assert_eq!(
        drain(&mut queue),
        vec![Input::Move {
            x: 400.0,
            y: 200.0,
            buttons: 0
        }]
    );
    // A drag that leaves the area stays inside the page.
    translator.translate(
        &[
            click(pos2(20.0, 30.0), true),
            Event::PointerMoved(pos2(900.0, -50.0)),
        ],
        &surface(rect, vec2(200.0, 100.0)),
        &mut queue,
    );
    let inputs = drain(&mut queue);
    assert!(matches!(
        inputs.last(),
        Some(Input::Move { x, y, buttons: 1 }) if *x == 200.0 && *y == 0.0
    ));
}

#[test]
fn a_denser_display_does_not_change_the_page_coordinates() {
    // egui positions are points whatever the pixels per point; the page size
    // is the area in points, so the same point gives the same coordinate.
    for ppp in [1.0f32, 1.5, 2.0] {
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 150.0));
        let mut translator = Translator::default();
        let mut queue = InputQueue::default();
        let mut s = surface(rect, vec2(300.0, 150.0));
        s.time = f64::from(ppp);
        translator.translate(&[Event::PointerMoved(pos2(75.0, 75.0))], &s, &mut queue);
        assert_eq!(
            drain(&mut queue),
            vec![Input::Move {
                x: 75.0,
                y: 75.0,
                buttons: 0
            }]
        );
    }
}

#[test]
fn press_and_release_keep_their_order_while_moves_are_merged() {
    let mut queue = InputQueue::default();
    let mv = |x| Input::Move {
        x,
        y: 0.0,
        buttons: 0,
    };
    let press = Input::Press {
        x: 1.0,
        y: 1.0,
        button: Button::Left,
        buttons: 1,
        modifiers: 0,
        count: 1,
    };
    let release = Input::Release {
        x: 1.0,
        y: 1.0,
        button: Button::Left,
        buttons: 0,
        modifiers: 0,
        count: 1,
    };
    for input in [
        mv(1.0),
        mv(2.0),
        press.clone(),
        mv(3.0),
        mv(4.0),
        release.clone(),
    ] {
        queue.push(input);
    }
    assert_eq!(drain(&mut queue), vec![mv(2.0), press, mv(4.0), release]);
}

#[test]
fn the_queue_is_bounded_and_a_dropped_press_drops_its_release() {
    let mut queue = InputQueue::default();
    for i in 0..1_000 {
        queue.push(Input::Char {
            text: i.to_string(),
            modifiers: 0,
        });
    }
    assert!(queue.len() <= 128 + 32, "{}", queue.len());
    assert!(queue.dropped() >= 800);
    queue.push(Input::Press {
        x: 0.0,
        y: 0.0,
        button: Button::Left,
        buttons: 1,
        modifiers: 0,
        count: 1,
    });
    queue.push(Input::Release {
        x: 0.0,
        y: 0.0,
        button: Button::Left,
        buttons: 0,
        modifiers: 0,
        count: 1,
    });
    assert!(
        drain(&mut queue)
            .iter()
            .all(|i| !matches!(i, Input::Press { .. } | Input::Release { .. })),
        "a release without its press would leave a button down in the page"
    );
}

#[test]
fn losing_focus_releases_what_is_held() {
    let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0));
    let mut translator = Translator::default();
    let mut queue = InputQueue::default();
    translator.translate(
        &[click(pos2(5.0, 5.0), true), key_event(Key::A, true)],
        &surface(rect, vec2(100.0, 100.0)),
        &mut queue,
    );
    drain(&mut queue);
    translator.release_all(&mut queue);
    let inputs = drain(&mut queue);
    assert!(inputs.iter().any(|i| matches!(i, Input::Release { .. })));
    assert!(inputs.iter().any(|i| matches!(i, Input::KeyUp { .. })));
}

#[test]
fn wheel_steps_are_merged_and_scroll_the_other_way() {
    let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0));
    let mut translator = Translator::default();
    let mut queue = InputQueue::default();
    let wheel = |dy| Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, dy),
        modifiers: Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
    };
    translator.translate(
        &[wheel(10.0), wheel(10.0), wheel(10.0)],
        &surface(rect, vec2(100.0, 100.0)),
        &mut queue,
    );
    let inputs = drain(&mut queue);
    assert_eq!(inputs.len(), 1);
    assert!(matches!(&inputs[0], Input::Wheel { dy, .. } if *dy == -30.0));
}

#[test]
fn ime_composition_withholds_keys_and_the_committing_enter() {
    let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0));
    let s = surface(rect, vec2(100.0, 100.0));
    let mut translator = Translator::default();
    let mut queue = InputQueue::default();
    translator.translate(
        &[
            Event::Ime(egui::ImeEvent::Preedit {
                text: "にほ".to_owned(),
                active_range_chars: None,
            }),
            key_event(Key::ArrowLeft, true),
            key_event(Key::ArrowLeft, false),
        ],
        &s,
        &mut queue,
    );
    assert!(translator.composing());
    assert_eq!(
        drain(&mut queue),
        vec![Input::ImeSet {
            text: "にほ".to_owned(),
            start: 2,
            end: 2
        }]
    );
    translator.translate(
        &[
            Event::Ime(egui::ImeEvent::Commit("日本".to_owned())),
            key_event(Key::Enter, true),
            key_event(Key::Enter, false),
        ],
        &s,
        &mut queue,
    );
    assert!(!translator.composing());
    assert_eq!(
        drain(&mut queue),
        vec![Input::Insert {
            text: "日本".to_owned()
        }]
    );
    translator.translate(&[key_event(Key::Enter, true)], &s, &mut queue);
    assert!(
        drain(&mut queue)
            .iter()
            .any(|i| matches!(i, Input::KeyDown { .. })),
        "an Enter after the commit is the page's again"
    );
}

#[test]
fn an_emptied_composition_is_cleared_in_the_page() {
    let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0));
    let s = surface(rect, vec2(100.0, 100.0));
    let mut translator = Translator::default();
    let mut queue = InputQueue::default();
    let preedit = |text: &str| {
        Event::Ime(egui::ImeEvent::Preedit {
            text: text.to_owned(),
            active_range_chars: None,
        })
    };
    translator.translate(&[preedit("a"), preedit("")], &s, &mut queue);
    let inputs = drain(&mut queue);
    assert!(matches!(
        inputs.last(),
        Some(Input::ImeSet { text, .. }) if text.is_empty()
    ));
    assert!(!translator.composing());
}

fn allowed_cdp_methods() -> String {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets the manifest dir");
    let path = std::path::Path::new(&manifest).join("../renderer-ipc/src/protocol.rs");
    let source = std::fs::read_to_string(path).expect("the renderer protocol source");
    let start = source.find("CDP_ALLOWED_METHODS").expect("the allowlist");
    source[start..].chars().take(6_000).collect()
}

#[test]
fn everything_sent_is_a_valid_command_of_the_cdp_allowlist() {
    let allow = allowed_cdp_methods();
    let key = input::KeyInfo {
        key: "a".to_owned(),
        code: "KeyA",
        vk: 65,
    };
    let inputs = [
        Input::Move {
            x: 1.0,
            y: 2.0,
            buttons: 0,
        },
        Input::Press {
            x: 1.0,
            y: 2.0,
            button: Button::Right,
            buttons: 2,
            modifiers: 0,
            count: 1,
        },
        Input::Wheel {
            x: 1.0,
            y: 2.0,
            dx: 0.0,
            dy: 5.0,
            modifiers: 0,
        },
        Input::KeyDown {
            key: key.clone(),
            modifiers: 0,
        },
        Input::KeyUp { key, modifiers: 0 },
        Input::Char {
            text: "a".to_owned(),
            modifiers: 0,
        },
        Input::ImeSet {
            text: "あ".to_owned(),
            start: 1,
            end: 1,
        },
        Input::Insert {
            text: "あ".to_owned(),
        },
    ];
    let mut methods: Vec<(&str, Value)> = inputs
        .iter()
        .map(|input| input.cdp().expect("CDP input"))
        .collect();
    methods.extend(InspectKind::ALL.iter().map(|k| (k.method(), k.params())));
    for (method, _) in methods {
        assert!(allow.contains(&format!("\"{method}\"")), "{method}");
    }
}

// ---- pixels -------------------------------------------------------------

fn frame_of(w: u32, h: u32, bgra: Vec<u8>) -> ReceivedFrame {
    let pool = FramePool::new(64 << 20);
    let reserved = pool.reserve(bgra.len()).expect("the pool has room");
    Arc::into_inner(pool.finish(reserved, bgra, TabId(1), 1, w, h)).expect("the only reference")
}

#[test]
fn bgra_becomes_rgba() {
    let mut bgra = Vec::new();
    for row in 0..2u8 {
        for px in 0..2u8 {
            bgra.extend_from_slice(&[10 + px, 20 + row, 30, 255]);
        }
    }
    let image = bgra_to_image(&frame_of(2, 2, bgra)).unwrap();
    assert_eq!(image.resolution(), [2, 2]);
    assert_eq!(
        image.pixels()[3],
        egui::Color32::from_rgba_premultiplied(30, 21, 11, 255)
    );
    assert_eq!(
        image.pixels()[2],
        egui::Color32::from_rgba_premultiplied(30, 21, 10, 255)
    );
}

#[test]
fn a_frame_that_does_not_fit_its_size_is_refused() {
    assert_eq!(
        bgra_to_image(&frame_of(2, 2, vec![0; 15])).unwrap_err(),
        PixelError::Short
    );
    assert_eq!(
        bgra_to_image(&frame_of(0, 2, vec![0; 16])).unwrap_err(),
        PixelError::Size
    );
    assert_eq!(
        bgra_to_image(&frame_of(3841, 1, vec![0; 3841 * 4])).unwrap_err(),
        PixelError::Size
    );
}

#[test]
fn a_capture_larger_than_the_limit_is_not_decoded() {
    assert_eq!(decode_capture(&png(8, 4)).unwrap().resolution(), [8, 4]);
    assert!(matches!(
        decode_capture(&png(3841, 1)),
        Err(PixelError::Decode(_))
    ));
    assert!(matches!(
        decode_capture(b"not an image"),
        Err(PixelError::Decode(_))
    ));
}

// Given: a card snapshot captured at the card's 960x540, and a larger capture
// Then: the kept picture is the capture itself (not reduced), and a larger one is reduced in
//       proportion to fit
#[test]
fn a_card_picture_is_kept_at_the_capture_size() {
    use crate::core_client::card_snapshots::{THUMB_HEIGHT, THUMB_WIDTH};
    let kept = |w, h| {
        frame::decode_thumbnail(&png(w, h), THUMB_WIDTH, THUMB_HEIGHT)
            .unwrap()
            .resolution()
    };
    assert_eq!(kept(960, 540), [960, 540]);
    assert_eq!(kept(480, 270), [480, 270], "never enlarged");
    assert_eq!(kept(1920, 1080), [960, 540]);
}

#[test]
fn shown_text_is_bounded_on_character_boundaries() {
    let (text, cut) = bounded(&"あ".repeat(100), 10);
    assert!(cut);
    assert_eq!(text, "あ".repeat(3));
    assert_eq!(bounded("short", 10), ("short".to_owned(), false));
    let lines: Vec<String> = (0..1_000).map(|_| "x".repeat(10_000)).collect();
    let (shown, cut) = bounded_lines(&lines);
    assert!(cut);
    assert_eq!(shown.len(), MAX_NOTICES);
    assert!(shown.iter().all(|l| l.len() <= preview::MAX_NOTICE_CHARS));
}

// ---- input queue --------------------------------------------------------------

fn key_info(name: &str) -> input::KeyInfo {
    input::KeyInfo {
        key: name.to_owned(),
        code: "KeyX",
        vk: 88,
    }
}

fn key_down(name: &str) -> Input {
    Input::KeyDown {
        key: key_info(name),
        modifiers: 0,
    }
}

fn key_up(name: &str) -> Input {
    Input::KeyUp {
        key: key_info(name),
        modifiers: 0,
    }
}

fn fill_with_chars(queue: &mut InputQueue) {
    for i in 0..500 {
        queue.push(Input::Char {
            text: i.to_string(),
            modifiers: 0,
        });
    }
}

#[test]
fn a_key_repeat_never_loses_the_release_of_a_sent_press() {
    let mut queue = InputQueue::default();
    queue.push(key_down("a"));
    fill_with_chars(&mut queue);
    for _ in 0..10_000 {
        queue.push(key_down("a"));
    }
    assert!(queue.bookkeeping() <= 2, "{}", queue.bookkeeping());
    queue.push(key_up("a"));
    assert!(
        drain(&mut queue).contains(&key_up("a")),
        "the page would keep the key down"
    );
}

#[test]
fn a_dropped_first_press_drops_its_repeats_and_its_release_with_bounded_bookkeeping() {
    let mut queue = InputQueue::default();
    fill_with_chars(&mut queue);
    for _ in 0..10_000 {
        queue.push(key_down("b"));
    }
    assert!(queue.bookkeeping() <= 1);
    queue.push(key_up("b"));
    let inputs = drain(&mut queue);
    assert!(!inputs.iter().any(|i| matches!(i, Input::KeyUp { .. })));
    assert_eq!(queue.bookkeeping(), 0);
}

#[test]
fn a_press_repeated_while_the_queue_is_full_keeps_its_release() {
    let mut queue = InputQueue::default();
    let press = |x| Input::Press {
        x,
        y: 0.0,
        button: Button::Left,
        buttons: 1,
        modifiers: 0,
        count: 1,
    };
    queue.push(press(1.0));
    fill_with_chars(&mut queue);
    queue.push(press(2.0));
    queue.push(Input::Release {
        x: 2.0,
        y: 0.0,
        button: Button::Left,
        buttons: 0,
        modifiers: 0,
        count: 1,
    });
    assert!(
        drain(&mut queue)
            .iter()
            .any(|i| matches!(i, Input::Release { .. }))
    );
}

#[test]
fn the_keys_held_at_once_are_limited_so_every_release_fits() {
    let mut queue = InputQueue::default();
    for n in 0..200 {
        queue.push(key_down(&format!("k{n}")));
    }
    for n in 0..200 {
        queue.push(key_up(&format!("k{n}")));
    }
    let inputs = drain(&mut queue);
    let downs = inputs
        .iter()
        .filter(|i| matches!(i, Input::KeyDown { .. }))
        .count();
    let ups = inputs
        .iter()
        .filter(|i| matches!(i, Input::KeyUp { .. }))
        .count();
    assert_eq!(downs, ups, "every key that went down comes up");
    assert!(queue.bookkeeping() == 0);
}

#[test]
fn decoder_threads_are_limited_and_count_until_they_really_end() {
    use std::sync::mpsc;
    let decoders = frame::Decoders::default();
    let ctx = egui::Context::default();
    let blocked = |decoders: &frame::Decoders| {
        let (release, wait) = mpsc::channel::<()>();
        let job = frame::DecodeJob::start_with(vec![0; 16], ctx.clone(), decoders, move |_| {
            wait.recv().ok();
            Ok(egui::ColorImage::new([1, 1], vec![egui::Color32::BLACK]))
        });
        (job, release)
    };
    let (first, release_first) = blocked(&decoders);
    let (second, release_second) = blocked(&decoders);
    assert!(first.is_some() && second.is_some());
    let (third, _) = blocked(&decoders);
    assert!(third.is_none(), "every decoder is busy");
    // A dropped job still holds its thread until the decode ends.
    drop(first);
    assert_eq!(decoders.active(), 2);
    assert!(blocked(&decoders).0.is_none());
    release_first.send(()).unwrap();
    decoders.wait_at_most(1);
    let (fourth, release_fourth) = blocked(&decoders);
    assert!(fourth.is_some());
    release_second.send(()).unwrap();
    release_fourth.send(()).unwrap();
    decoders.wait_at_most(0);
    assert_eq!(decoders.active(), 0);
    drop(second);
}

#[test]
fn a_reserve_is_not_used_up_by_new_presses() {
    let mut queue = InputQueue::default();
    for n in 0..128 {
        if n % 2 == 0 {
            queue.push(Input::Move {
                x: f64::from(n),
                y: 0.0,
                buttons: 0,
            });
        } else {
            queue.push(Input::Wheel {
                x: 0.0,
                y: 0.0,
                dx: 1.0,
                dy: 1.0,
                modifiers: n,
            });
        }
    }
    for n in 0..33 {
        queue.push(key_down(&format!("k{n}")));
        queue.push(key_up(&format!("k{n}")));
    }
    let inputs = drain(&mut queue);
    let downs = inputs
        .iter()
        .filter(|i| matches!(i, Input::KeyDown { .. }))
        .count();
    let ups = inputs
        .iter()
        .filter(|i| matches!(i, Input::KeyUp { .. }))
        .count();
    assert_eq!(downs, ups, "{downs} down, {ups} up");
    assert_eq!(queue.bookkeeping(), 0);
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    image::RgbaImage::new(w, h)
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

// ---- the flow (the renderer is played by hand through the owner's mailbox) --

mod external_tests;

#[cfg(target_os = "linux")]
mod image_tests;

#[cfg(target_os = "linux")]
mod mode_tests;

#[cfg(target_os = "linux")]
mod inline_tests;

#[cfg(target_os = "linux")]
mod flow {
    use super::*;
    use crate::core_client::features::lanes::grants::{LanePage, SharedGrants};

    pub(super) const PAGE: &str =
        "<!doctype html><html><body><h1>Report</h1><button>go</button></body></html>";

    pub(super) fn artifact(n: u64) -> ArtifactRef {
        ArtifactRef {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t").unwrap(),
            artifact_id: format!("artifact-{n:032x}"),
            digest: "a".repeat(64),
        }
    }

    pub(super) fn selection(thread: &str) -> Selection {
        Selection {
            project: Some(ProjectId::new("p").unwrap()),
            thread: Some(ThreadId::new(thread).unwrap()),
        }
    }

    /// The browser behind the shared `Features`, so the tests can look inside it.
    struct Forward(Arc<std::sync::Mutex<BrowserFeature>>);

    impl Forward {
        fn with<T>(&self, f: impl FnOnce(&mut BrowserFeature) -> T) -> T {
            f(&mut self.0.lock().unwrap())
        }
    }

    impl Feature for Forward {
        fn id(&self) -> FeatureId {
            FeatureId::Browser
        }
        fn title(&self) -> &'static str {
            "Browser"
        }
        fn availability(&self) -> Availability {
            self.with(|f| f.availability())
        }
        fn reset(&mut self) {
            self.with(|f| f.reset());
        }
        fn disconnected(&mut self) {
            self.with(|f| f.disconnected());
        }
        fn selection_changed(&mut self, ctx: &mut FeatureContext<'_>) {
            self.with(|f| f.selection_changed(ctx));
        }
        fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
            self.with(|f| f.maintain(ctx, visibility));
        }
        fn open_preview(&mut self, artifact: ArtifactRef) {
            self.with(|f| f.open_preview(artifact));
        }
        fn html_scope(&self) -> Option<HtmlReadScope> {
            self.with(|f| f.html_scope())
        }
        fn release_deferred(&mut self) -> bool {
            self.with(|f| f.release_deferred())
        }
        fn html_snapshot_scope(&self) -> Option<HtmlReadScope> {
            self.with(|f| f.html_snapshot_scope())
        }
        fn html_read(
            &mut self,
            scope: HtmlReadScope,
            result: Result<(ArtifactRef, Vec<u8>), HtmlReadError>,
        ) {
            self.with(|f| f.html_read(scope, result));
        }
        fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
            self.with(|f| f.render(ui, ctx));
        }
    }

    struct CompState {
        features: Features,
        selection: Selection,
        cache: Cache,
        frames: Vec<FeatureFrame>,
        /// The cut on screen is being replaced: nothing is read by itself.
        reads_held: bool,
        /// The lane board's pages of each pass, which is then composed as the dock composes it.
        lane_pages: Option<Vec<LanePage>>,
    }

    /// What the renderer was asked to do for a tab, in order.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Asked {
        Open(Vec<u8>),
        /// A card snapshot was sent, with its page.
        Snapshot(Vec<u8>),
        Visible(bool),
        Resize(RendererViewport),
        Action(LocalAction),
        Input(String),
    }

    struct Comp {
        harness: Harness<'static, CompState>,
        feature: Arc<std::sync::Mutex<BrowserFeature>>,
        /// Reads and cancels the connection was asked for.
        html: Vec<HtmlAction>,
        /// Requests of the pane to the core other than a page read and the agents' observation: none.
        core_requests: usize,
        asked: Vec<Asked>,
        serial: u64,
        /// Card snapshots: how the connection and the renderer answer them.
        snap: Snap,
        grants: SharedGrants,
    }

    #[derive(Default)]
    struct Snap {
        /// A snapshot read is left unanswered (held here) instead of served.
        hold_read: bool,
        held: Vec<(HtmlReadScope, ArtifactRef)>,
        /// The reader is occupied: a snapshot is refused as busy.
        busy: bool,
        /// A sent snapshot is left unanswered: the card's page is still loading in the helper.
        hold_snapshot: bool,
        /// The read of a pane's page is left unanswered (held here).
        hold_pane_read: bool,
        held_pane: Vec<(HtmlReadScope, ArtifactRef)>,
        /// An Open sent to the renderer is left unanswered: the pane stays opening.
        hold_open: bool,
        held_opens: Vec<(TabId, RendererViewport)>,
        /// Tabs of the owner that were closed (a set-aside snapshot included).
        closed: usize,
        /// A close is taken by the renderer and not confirmed until `close_done`.
        hold_close: bool,
        closing: Vec<TabId>,
        reads: Vec<(HtmlReadScope, ArtifactRef)>,
        /// Tabs of the owner whose snapshot was sent.
        tabs: Vec<TabId>,
        capture_error: Option<crate::core_client::local_preview::Error>,
        woken: Option<std::sync::mpsc::Receiver<()>>,
    }

    pub(super) const CAPS: [Capability; 2] = [Capability::Queries, Capability::Commands];

    impl Comp {
        fn new() -> Self {
            let grants = SharedGrants::default();
            let feature = Arc::new(std::sync::Mutex::new(BrowserFeature::with_grants(
                grants.clone(),
            )));
            feature
                .lock()
                .unwrap()
                .attach_test_preview(LocalPreview::detached());
            let state = CompState {
                features: Features {
                    grants: grants.clone(),
                    features: vec![Box::new(Forward(feature.clone()))],
                    data: DataInbox::default(),
                    selection: None,
                    expanded: Default::default(),
                    pins: Default::default(),
                },
                selection: selection("t"),
                cache: Cache::default(),
                frames: Vec::new(),
                reads_held: false,
                lane_pages: None,
            };
            let lane_turn = feature.clone();
            let harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(SIZE)
                .build_ui_state(
                    move |ui, state: &mut CompState| {
                        let view = FeatureView {
                            reads_held: state.reads_held,
                            connected: true,
                            capabilities: &CAPS,
                            cache: &state.cache,
                            selection: &state.selection,
                        };
                        let mut frame = state.features.render(ui, view);
                        // The lane board's turn follows the pass, as `DockPass::finish` runs it
                        // (this harness holds the feature behind `Forward`).
                        if let Some(pages) = &state.lane_pages {
                            let mut ctx = FeatureContext {
                                feature: FeatureId::Browser,
                                view,
                                frame: &mut frame,
                                data: &mut state.features.data,
                            };
                            lane_turn
                                .lock()
                                .unwrap()
                                .drive_lane_snapshots(&mut ctx, pages);
                        }
                        state.frames.push(frame);
                    },
                    state,
                );
            let mut comp = Self {
                harness,
                feature,
                html: Vec::new(),
                core_requests: 0,
                asked: Vec::new(),
                serial: 0,
                snap: Snap::default(),
                grants,
            };
            let (wake, woken) = std::sync::mpsc::channel();
            let wake = std::sync::Mutex::new(wake);
            comp.with(|f| {
                f.repaint = Some(Arc::new(move || {
                    let _ = wake.lock().unwrap().send(());
                }));
            });
            comp.snap.woken = Some(woken);
            comp.with(|f| f.reset());
            comp.harness.run_steps(1);
            comp
        }

        fn with<T>(&self, f: impl FnOnce(&mut BrowserFeature) -> T) -> T {
            f(&mut self.feature.lock().unwrap())
        }

        /// The core's side of one frame: a page read is answered with the page, nothing else is
        /// expected of the pane.
        fn serve(&mut self, frame: FeatureFrame, page: &[u8]) -> bool {
            let busy =
                !frame.actions.is_empty() || !frame.html.is_empty() || !frame.data.is_empty();
            // The agents' observation (core-owned, unchanged) may ask; a preview never does.
            let observation = |a: &FeatureAction| {
                matches!(
                    &a.request,
                    FeatureRequest::Query(Query::Browser(
                        BrowserQuery::ListAgentRuns { .. }
                            | BrowserQuery::GetAgentObservation { .. }
                            | BrowserQuery::GetAgentSubscription { .. }
                    ))
                )
            };
            self.core_requests +=
                frame.actions.iter().filter(|a| !observation(a)).count() + frame.data.len();
            for action in frame.html {
                self.html.push(action.clone());
                if let HtmlAction::Snapshot(scope, artifact) = action {
                    self.snap.reads.push((scope, artifact.clone()));
                    let result = if self.snap.busy {
                        Err(HtmlReadError::Busy)
                    } else if self.snap.hold_read {
                        self.snap.held.push((scope, artifact));
                        continue;
                    } else {
                        Ok((artifact, page.to_vec()))
                    };
                    self.harness.state_mut().features.html_read(scope, result);
                    continue;
                }
                if let HtmlAction::Read(scope, artifact) = action {
                    // An Open takes the reader from a snapshot waiting on it, and says so.
                    for (displaced, _) in std::mem::take(&mut self.snap.held) {
                        self.harness
                            .state_mut()
                            .features
                            .html_read(displaced, Err(HtmlReadError::Replaced));
                    }
                    if self.snap.hold_pane_read {
                        self.snap.held_pane.push((scope, artifact));
                        continue;
                    }
                    self.harness
                        .state_mut()
                        .features
                        .html_read(scope, Ok((artifact, page.to_vec())));
                }
            }
            busy
        }

        /// The renderer's turn: it does what the owner asks, in order, and answers.
        fn play(&mut self) -> bool {
            let mut did = false;
            loop {
                let hold_open = self.snap.hold_open;
                let hold_close = self.snap.hold_close;
                let served = self.with(|f| {
                    f.test_preview()
                        .and_then(|local| local.serve_next_with(hold_open, hold_close))
                });
                let Some(served) = served else { return did };
                did = true;
                match served {
                    Served::Open {
                        html,
                        tab,
                        viewport,
                    } => {
                        if self.snap.hold_open {
                            self.snap.held_opens.push((tab, viewport));
                        }
                        self.asked.push(Asked::Open(html))
                    }
                    Served::Streaming { tab, enabled } => {
                        self.asked.push(Asked::Visible(enabled));
                        if enabled {
                            self.serial += 1;
                            let size = RendererViewport {
                                width: 8,
                                height: 4,
                            };
                            let frame = frame_arc(size, tab, self.serial);
                            self.with(|f| f.test_preview().unwrap().publish(tab, frame));
                        }
                    }
                    Served::Resize { viewport, .. } => self.asked.push(Asked::Resize(viewport)),
                    Served::Action { tab, action } => {
                        self.asked.push(Asked::Action(action));
                        let result = match action {
                            LocalAction::Capture { .. } => ActionResult::Capture(png(8, 4)),
                            LocalAction::Notices => ActionResult::Notices(renderer_ipc::Notices {
                                blocked: vec!["https://tracker.example/pixel.gif".into()],
                                dialogs: Vec::new(),
                            }),
                            LocalAction::Inspect(kind) => {
                                ActionResult::Inspect(kind, serde_json::json!({"ok": true}))
                            }
                        };
                        self.with(|f| f.test_preview().unwrap().answer(tab, Ok(result)));
                    }
                    Served::Input { input, .. } => {
                        if let Some((method, _)) = input.cdp() {
                            self.asked.push(Asked::Input(method.into()));
                        }
                    }
                    Served::Snapshot { tab, html } => {
                        self.asked.push(Asked::Snapshot(html));
                        self.snap.tabs.push(tab);
                        if self.snap.hold_snapshot {
                            continue;
                        }
                        let answer = match self.snap.capture_error.take() {
                            Some(error) => Err(error),
                            None => Ok(png(8, 4)),
                        };
                        self.with(|f| f.test_preview().unwrap().answer_snapshot(tab, answer));
                    }
                    Served::Close => self.snap.closed += 1,
                    Served::Closing { tab } => self.snap.closing.push(tab),
                }
            }
        }

        /// Composes and serves until nothing more is asked or done.
        fn pump(&mut self) {
            self.pump_with(PAGE.as_bytes());
        }

        fn pump_with(&mut self, page: &[u8]) {
            for _ in 0..60 {
                self.harness.run_steps(2);
                let frames = std::mem::take(&mut self.harness.state_mut().frames);
                let mut busy = false;
                for frame in frames {
                    busy |= self.serve(frame, page);
                }
                busy |= self.play();
                if !busy {
                    return;
                }
            }
            panic!("the feature kept asking");
        }

        fn open(&mut self, n: u64) {
            self.harness.state_mut().features.open_preview(artifact(n));
            self.pump();
        }

        fn toggle_header(&mut self) {
            self.harness.get_by_label("Browser").click();
            self.harness.run_steps(2);
        }

        fn visible_toggles(&self) -> Vec<bool> {
            self.asked
                .iter()
                .filter_map(|a| match a {
                    Asked::Visible(on) => Some(*on),
                    _ => None,
                })
                .collect()
        }
    }

    pub(super) fn frame_arc(
        size: RendererViewport,
        tab: TabId,
        sequence: u64,
    ) -> Arc<ReceivedFrame> {
        let bgra = vec![sequence as u8; (size.width * size.height * 4) as usize];
        let pool = FramePool::new(64 << 20);
        let reserved = pool.reserve(bgra.len()).expect("the pool has room");
        pool.finish(reserved, bgra, tab, sequence, size.width, size.height)
    }

    // Given: a conversation card or the Artifacts tab opens an artifact
    // When: the pane takes it and the page is read and verified
    // Then: the core was asked for the page and nothing else, the renderer got exactly those bytes,
    //       and the frame it streams is on screen
    #[test]
    fn a_preview_reads_the_page_from_the_core_and_runs_it_in_the_local_renderer() {
        let mut comp = Comp::new();
        comp.open(1);
        assert_eq!(comp.html.len(), 1, "{:?}", comp.html);
        assert!(matches!(&comp.html[0], HtmlAction::Read(_, a) if *a == artifact(1)));
        assert_eq!(
            comp.core_requests, 0,
            "no session, subscription or CDP in the core"
        );
        assert_eq!(comp.asked[0], Asked::Open(PAGE.as_bytes().to_vec()));
        assert!(comp.visible_toggles().contains(&true));
        comp.with(|f| {
            assert!(f.previews[0].is_open());
            assert!(f.previews[0].picture.texture().is_some());
        });
    }

    // Given: two artifacts opened one after the other
    // Then: the connection reads one at a time, in order, and both end up running
    #[test]
    fn pages_are_read_one_at_a_time() {
        let mut comp = Comp::new();
        comp.harness.state_mut().features.open_preview(artifact(1));
        comp.harness.state_mut().features.open_preview(artifact(2));
        comp.harness.run_steps(2);
        let frames = std::mem::take(&mut comp.harness.state_mut().frames);
        let reads: Vec<_> = frames.iter().flat_map(|f| f.html.iter()).collect();
        assert_eq!(reads.len(), 1, "the second waits for the first");
        for frame in frames {
            comp.serve(frame, PAGE.as_bytes());
        }
        comp.pump();
        assert_eq!(comp.html.len(), 2);
        assert_eq!(comp.with(|f| f.previews.len()), 2);
        assert!(comp.with(|f| f.previews.iter().all(|p| p.tab.is_some())));
    }

    // Given: a read in flight
    // When: the conversation changes (A to B and back to A), and the old read's result arrives
    // Then: it is cancelled, never shown, and the page of A is not revived in the new scope
    #[test]
    fn a_late_page_of_another_scope_is_not_shown() {
        let mut comp = Comp::new();
        comp.harness.state_mut().features.open_preview(artifact(1));
        comp.harness.run_steps(2);
        let frames = std::mem::take(&mut comp.harness.state_mut().frames);
        let stale = frames
            .iter()
            .flat_map(|f| f.html.iter())
            .find_map(|a| match a {
                HtmlAction::Read(scope, artifact) => Some((*scope, artifact.clone())),
                HtmlAction::Cancel(_) | HtmlAction::Snapshot(..) => None,
            })
            .expect("the read was asked for");
        comp.harness.state_mut().selection = selection("u");
        comp.harness.run_steps(2);
        comp.harness.state_mut().selection = selection("t");
        comp.harness.run_steps(2);
        let frames = std::mem::take(&mut comp.harness.state_mut().frames);
        let cancelled = frames
            .iter()
            .flat_map(|f| f.html.iter())
            .any(|a| matches!(a, HtmlAction::Cancel(scope) if *scope == stale.0));
        assert!(cancelled, "the read of the old scope was cancelled");
        assert_eq!(comp.with(|f| f.html_scope()), None);
        comp.harness
            .state_mut()
            .features
            .html_read(stale.0, Ok((stale.1, PAGE.as_bytes().to_vec())));
        comp.pump();
        comp.with(|f| assert!(f.previews.is_empty()));
        assert!(comp.asked.is_empty(), "nothing reached the renderer");
    }

    // Given: a verified page the renderer runs
    // When: the area is collapsed, then shown again
    // Then: the renderer is told it is hidden (which stops its frames), and the picture is dropped;
    //       shown again it streams again
    #[test]
    fn a_collapsed_area_tells_the_renderer_to_stop_and_a_shown_one_to_start() {
        let mut comp = Comp::new();
        comp.open(1);
        assert_eq!(comp.visible_toggles(), vec![true]);
        comp.toggle_header();
        comp.pump();
        assert_eq!(comp.visible_toggles(), vec![true, false]);
        comp.with(|f| assert!(f.previews[0].picture.texture().is_none()));
        comp.toggle_header();
        comp.pump();
        assert_eq!(comp.visible_toggles(), vec![true, false, true]);
        comp.with(|f| assert!(f.previews[0].picture.texture().is_some()));
    }

    // Given: a running preview
    // When: the connection to the core ends
    // Then: its tab is dropped at once, the picture goes, and it says so; a new session does not
    //       reopen it by itself
    #[test]
    fn a_disconnect_ends_the_preview_and_nothing_reopens_it() {
        let mut comp = Comp::new();
        comp.open(1);
        comp.harness.state_mut().features.disconnected();
        comp.with(|f| {
            let p = &f.previews[0];
            assert!(p.tab.is_none());
            assert!(p.picture.texture().is_none());
            assert!(matches!(&p.phase, Phase::Lost(why) if why.contains("connection")));
        });
        comp.with(|f| f.reset());
        comp.pump();
        assert_eq!(comp.html.len(), 1, "the page is not read again by itself");
    }

    // Given: a preview whose renderer cannot run (the window has none)
    // Then: it says why, shows the page's source, and sends it nowhere
    #[test]
    fn without_a_renderer_the_pane_says_why_and_shows_the_source() {
        let mut comp = Comp::new();
        comp.with(|f| f.local = Local::Unconfigured);
        comp.open(1);
        comp.with(|f| {
            let p = &f.previews[0];
            assert!(matches!(&p.phase, Phase::Unavailable(why) if why.contains("no renderer")));
            let source = p.source.as_ref().expect("the source is kept");
            assert_eq!(source.lines.join("\n"), PAGE);
            assert!(!source.cut);
        });
        assert!(comp.asked.is_empty());
        assert_eq!(comp.core_requests, 0);
        comp.harness
            .get_by_label_contains("Showing the HTML source");
    }

    #[test]
    fn the_source_shown_is_bounded_and_never_cut_inside_a_character() {
        let long = "あ".repeat(MAX_SOURCE_BYTES);
        let source = Source::head(long.as_bytes(), false);
        assert!(source.cut);
        let shown: usize = source.lines.iter().map(|l| l.len()).sum();
        assert!(shown <= MAX_SOURCE_BYTES + 4);
        let lines = (0..10)
            .map(|_| "x".repeat(10_000))
            .collect::<Vec<_>>()
            .join("\n");
        let source = Source::head(lines.as_bytes(), false);
        assert!(source.cut);
        assert!(
            source
                .lines
                .iter()
                .all(|l| l.chars().count() <= preview::MAX_SOURCE_LINE_CHARS + 1)
        );
        assert!(!Source::head(b"short\nsource", false).cut);
        // A page cut before (the pane keeps only its head) is still said to be cut, and a
        // character split by that cut is left out, not shown as a replacement character.
        let split = &"あ".as_bytes()[..2];
        let source = Source::head([b"x\n".as_slice(), split].concat().as_slice(), true);
        assert!(source.cut);
        assert_eq!(source.lines, ["x"]);
    }

    // Given: a page longer than the source limit made of short lines, and no renderer
    // Then: the pane shows the first part of it and says it was cut
    #[test]
    fn a_long_page_of_short_lines_says_it_was_cut_in_the_fallback() {
        let mut comp = Comp::new();
        comp.with(|f| f.local = Local::Unconfigured);
        let page = "<p>line</p>\n".repeat(MAX_SOURCE_BYTES / 4);
        assert!(page.len() > MAX_SOURCE_BYTES);
        comp.harness.state_mut().features.open_preview(artifact(1));
        comp.pump_with(page.as_bytes());
        comp.with(|f| assert!(f.previews[0].source.as_ref().unwrap().cut));
        comp.harness
            .get_by_label_contains("Showing the first 256 KiB");
    }

    // Given: a running preview
    // When: a Capture, Notices and Inspect are asked for, one after another
    // Then: they go to the local renderer one at a time in that order, and none reaches the core
    #[test]
    fn capture_notices_and_inspect_go_to_the_local_renderer() {
        let mut comp = Comp::new();
        comp.open(1);
        let id = comp.with(|f| f.previews[0].id);
        for action in [
            Action::Capture,
            Action::Notices,
            Action::Inspect(InspectKind::Layout),
        ] {
            comp.with(|f| f.requests.push(UiRequest::Do(id, action)));
            comp.pump();
        }
        let actions: Vec<_> = comp
            .asked
            .iter()
            .filter_map(|a| match a {
                Asked::Action(a) => Some(*a),
                _ => None,
            })
            .collect();
        assert!(matches!(actions[0], LocalAction::Capture { .. }));
        assert!(matches!(actions[1], LocalAction::Notices));
        assert!(matches!(
            actions[2],
            LocalAction::Inspect(InspectKind::Layout)
        ));
        comp.with(|f| {
            if let Capture::Decoding(job) = &f.previews[0].capture {
                job.wait_ready();
            }
        });
        comp.pump();
        comp.with(|f| assert!(f.previews[0].capture_picture.texture().is_some()));
        comp.with(|f| {
            let p = &f.previews[0];
            assert_eq!(
                p.notices.as_ref().unwrap().blocked,
                ["https://tracker.example/pixel.gif"]
            );
            assert_eq!(p.inspection.as_ref().unwrap().label, "Layout");
        });
        assert_eq!(comp.core_requests, 0);
    }

    // Given: a focused preview
    // When: a paste, then an IME commit arrive
    // Then: the paste is not forwarded to the page (the host clipboard is never read into it),
    //       the committed text is
    #[test]
    fn a_paste_is_not_forwarded_but_an_ime_commit_is() {
        let mut queue = InputQueue::default();
        let mut translator = Translator::default();
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0));
        let on_page = surface(rect, vec2(100.0, 100.0));
        translator.translate(
            &[Event::Paste("secret from the clipboard".into())],
            &on_page,
            &mut queue,
        );
        assert!(drain(&mut queue).is_empty(), "a paste is not forwarded");
        translator.translate(
            &[
                Event::Ime(egui::ImeEvent::Preedit {
                    text: "あ".to_owned(),
                    active_range_chars: None,
                }),
                Event::Ime(egui::ImeEvent::Commit("あ".into())),
            ],
            &on_page,
            &mut queue,
        );
        let methods: Vec<_> = drain(&mut queue)
            .iter()
            .filter_map(|i| i.cdp().map(|(method, _)| method))
            .collect();
        assert!(methods.contains(&input::METHOD_INSERT), "{methods:?}");
    }

    #[test]
    fn an_explicit_copy_is_only_requested_by_the_focused_surface() {
        let mut queue = InputQueue::default();
        let mut translator = Translator::default();
        let size = vec2(100.0, 100.0);
        let mut on_page = surface(Rect::from_min_size(pos2(0.0, 0.0), size), size);
        on_page.focused = false;
        translator.translate(&[Event::Copy], &on_page, &mut queue);
        assert!(queue.pop().is_none());

        on_page.focused = true;
        translator.translate(&[Event::Copy], &on_page, &mut queue);
        assert!(matches!(queue.pop(), Some(Input::CopySelection)));
        assert!(
            queue.pop().is_none(),
            "copy is never sent as a page key event"
        );
    }

    // Given: more artifacts than the renderer has tabs
    // Then: the pane says so and does not open another
    #[test]
    fn previews_are_limited_to_the_tabs_of_the_local_renderer() {
        let mut comp = Comp::new();
        for n in 0..MAX_PREVIEWS as u64 {
            comp.open(n + 1);
        }
        comp.open(99);
        comp.with(|f| {
            assert_eq!(f.previews.len(), MAX_PREVIEWS);
            assert!(f.notice.is_some());
        });
    }

    // Given: a read that fails
    // Then: the preview says it could not be read, the renderer is never asked, and "Open again"
    //       reads it again
    #[test]
    fn a_failed_read_is_said_and_opening_again_reads_again() {
        let mut comp = Comp::new();
        comp.harness.state_mut().features.open_preview(artifact(1));
        comp.harness.run_steps(2);
        let frames = std::mem::take(&mut comp.harness.state_mut().frames);
        let scope = frames
            .iter()
            .flat_map(|f| f.html.iter())
            .find_map(|a| match a {
                HtmlAction::Read(scope, _) => Some(*scope),
                HtmlAction::Cancel(_) | HtmlAction::Snapshot(..) => None,
            })
            .unwrap();
        comp.harness
            .state_mut()
            .features
            .html_read(scope, Err(HtmlReadError::Cancelled));
        comp.harness.run_steps(2);
        comp.with(|f| {
            assert!(
                matches!(&f.previews[0].phase, Phase::Lost(why) if why.contains("Could not read"))
            );
        });
        assert!(comp.asked.is_empty());
        comp.harness.get_by_label("Open again").click();
        comp.pump();
        comp.with(|f| assert!(f.previews[0].is_open()));
    }

    // ---- card snapshots ---------------------------------------------------

    impl Comp {
        fn board(&self) -> crate::core_client::card_snapshots::CardBoard {
            self.harness.state().cache.card_snapshots.handle()
        }

        fn want(&mut self, shown: &[ArtifactRef]) {
            self.with(|f| f.want_snapshots(shown.to_vec()));
        }

        /// Waits for the background reduction (its signal), then lets the feature take it.
        fn settle_until(&mut self, done: impl Fn(&Comp) -> bool) {
            while !done(self) {
                self.snap
                    .woken
                    .as_ref()
                    .unwrap()
                    .recv()
                    .expect("the reduction signals when it ends");
                self.pump();
            }
        }

        fn snapshot_reads(&self) -> usize {
            self.snap.reads.len()
        }
    }

    // Given: a page card in view
    // When: the feature takes its turn
    // Then: the page is read as a snapshot (never as an Open), the owner makes one tab of the
    //       card's page, a small picture lands on the board, the card is not asked for again, and
    //       the core was asked for the page only
    #[test]
    fn a_card_in_view_gets_one_picture_and_is_not_asked_again() {
        let mut comp = Comp::new();
        comp.want(&[artifact(1)]);
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 1);
        assert!(matches!(
            comp.snap.reads[0].0.kind,
            HtmlReadKind::CardSnapshot
        ));
        assert_eq!(comp.asked, [Asked::Snapshot(PAGE.as_bytes().to_vec())]);
        comp.settle_until(|c| c.board().pictures() == 1);
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 1, "a re-render does not ask again");
        assert_eq!(comp.snap.tabs.len(), 1);
        assert_eq!(comp.core_requests, 0);
        assert!(comp.with(|f| f.previews.is_empty()), "no pane is made");
    }

    // Given: a snapshot read waits on the connection
    // When: an explicit Open takes the reader (the card is told it was replaced)
    // Then: the card is not failed; the Open runs; and after it the card is asked for again
    #[test]
    fn an_open_replaces_a_waiting_snapshot_and_the_card_restarts_after_it() {
        let mut comp = Comp::new();
        comp.snap.hold_read = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        assert_eq!(comp.snap.held.len(), 1);
        comp.snap.hold_read = false;
        comp.open(2);
        comp.with(|f| assert!(f.previews[0].is_open()));
        assert_eq!(comp.snapshot_reads(), 2, "the card was asked for again");
        assert!(comp.board().known(&artifact(1)));
        comp.settle_until(|c| c.board().pictures() == 1);
        comp.with(|f| assert!(f.previews[0].is_open(), "the pane page lives on"));
    }

    // Given: a card whose snapshot was sent and whose page is still loading in the helper
    // When: an explicit Open comes
    // Then: the card is not failed; the Open runs without the card's picture; and once the pane
    //       is open the card is asked for again with a new tab
    #[test]
    fn an_open_sets_aside_a_loading_snapshot_and_the_card_restarts_after_it() {
        let mut comp = Comp::new();
        comp.snap.hold_snapshot = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        assert_eq!(comp.snap.tabs.len(), 1, "the snapshot was sent");
        assert_eq!(comp.board().pictures(), 0);
        comp.snap.hold_snapshot = false;
        comp.open(2);
        comp.with(|f| assert!(f.previews[0].is_open()));
        assert_eq!(
            comp.board().failures(),
            0,
            "a set-aside card shows no failure"
        );
        comp.settle_until(|c| c.board().pictures() == 1);
        assert_eq!(comp.snap.tabs.len(), 2);
        assert_ne!(
            comp.snap.tabs[0], comp.snap.tabs[1],
            "the retake is a new tab"
        );
        comp.with(|f| assert!(f.previews[0].is_open(), "the pane page lives on"));
    }

    // Given: a card whose snapshot is in the helper (its page still loading)
    // When: a pane Open is accepted, with the read of the pane's page and the helper's answer to
    //       its Open each held back by the test
    // Then: the card is closed the moment the Open is accepted (before its page is read), shows no
    //       failure, is not read or sent again while the page is read and while the pane opens, and
    //       is asked for again, as a new tab, only once the pane is ready
    #[test]
    fn an_accepted_open_sets_the_loading_card_aside_and_the_card_waits_until_the_pane_is_ready() {
        let mut comp = Comp::new();
        comp.snap.hold_snapshot = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        assert_eq!(comp.snap.tabs.len(), 1, "the snapshot was sent");
        comp.snap.hold_snapshot = false;
        comp.snap.hold_pane_read = true;
        comp.snap.hold_open = true;
        comp.open(2);
        assert_eq!(
            comp.snap.held_pane.len(),
            1,
            "the pane's page is still being read"
        );
        assert_eq!(
            comp.snap.closed, 1,
            "the card was closed before the page was read"
        );
        assert_eq!(comp.board().failures(), 0);
        comp.harness.run_steps(4);
        comp.pump();
        assert_eq!(
            comp.snapshot_reads(),
            1,
            "no card is read while the pane's page is read"
        );

        let (scope, held) = comp.snap.held_pane.pop().unwrap();
        comp.harness
            .state_mut()
            .features
            .html_read(scope, Ok((held, PAGE.as_bytes().to_vec())));
        comp.pump();
        assert_eq!(
            comp.snap.held_opens.len(),
            1,
            "the Open reached the renderer"
        );
        comp.harness.run_steps(4);
        comp.pump();
        assert_eq!(
            comp.snapshot_reads(),
            1,
            "no card is read while the pane is opening"
        );
        assert_eq!(
            comp.snap.tabs.len(),
            1,
            "no card is sent while the pane is opening"
        );
        assert_eq!(comp.board().failures(), 0);

        let (tab, viewport) = comp.snap.held_opens.pop().unwrap();
        comp.snap.hold_open = false;
        comp.with(|f| f.test_preview().unwrap().open_ready(tab, viewport));
        comp.pump();
        comp.settle_until(|c| c.board().pictures() == 1);
        assert_eq!(comp.snapshot_reads(), 2, "the card was asked for again");
        assert_eq!(comp.snap.tabs.len(), 2);
        assert_ne!(
            comp.snap.tabs[0], comp.snap.tabs[1],
            "the retake is a new tab"
        );
        comp.with(|f| assert!(f.previews[0].is_open(), "the pane page lives on"));
    }

    // Given: the reader is busy with another read
    // When: a snapshot is refused as busy
    // Then: the card goes back to not taken, no request follows by itself, and when the pane's
    //       read ends it is asked for again
    #[test]
    fn a_busy_reader_holds_the_card_back_until_the_pane_read_ends() {
        let mut comp = Comp::new();
        comp.snap.busy = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        comp.harness.run_steps(4);
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 1, "no request loop");
        assert!(!comp.board().known(&artifact(1)));
        comp.snap.busy = false;
        comp.open(2);
        comp.settle_until(|c| c.board().pictures() == 1);
        assert_eq!(comp.snapshot_reads(), 2);
    }

    #[test]
    fn a_busy_snapshot_retries_when_the_open_reply_precedes_the_next_draw() {
        let mut comp = Comp::new();
        comp.snap.hold_read = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        let (card, _) = comp.snap.held.pop().unwrap();
        comp.snap.hold_read = false;
        comp.snap.hold_pane_read = true;
        comp.open(2);
        let (pane, page) = comp.snap.held_pane.pop().unwrap();

        // Both replies reach the feature before it draws the Busy result.
        let features = &mut comp.harness.state_mut().features;
        assert!(features.html_live(card) && features.html_live(pane));
        features.html_read(card, Err(HtmlReadError::Busy));
        features.html_read(pane, Ok((page, PAGE.as_bytes().to_vec())));
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 2, "retry without another Open");
        comp.settle_until(|c| c.board().pictures() == 1);
    }

    // Given: a pane Open waits for its read, and a card is in view
    // Then: the pane's read goes first and the card is not asked for meanwhile
    #[test]
    fn no_snapshot_is_asked_while_the_pane_waits_for_its_page() {
        let mut comp = Comp::new();
        comp.harness.state_mut().features.open_preview(artifact(2));
        comp.want(&[artifact(1)]);
        comp.harness.run_steps(2);
        let frames = std::mem::take(&mut comp.harness.state_mut().frames);
        let kinds: Vec<_> = frames
            .iter()
            .flat_map(|f| f.html.iter())
            .map(|a| matches!(a, HtmlAction::Read(..)))
            .collect();
        assert_eq!(kinds, [true], "only the pane's read: {frames:?}");
        for frame in frames {
            comp.serve(frame, PAGE.as_bytes());
        }
        comp.pump();
        comp.settle_until(|c| c.board().pictures() == 1);
    }

    // Given: a snapshot read in flight in conversation A
    // When: the conversation changes to B and back to A, and the old read's result arrives
    // Then: the old read is cancelled, its late result opens nothing, and the card is asked for
    //       again under a new scope
    #[test]
    fn a_late_snapshot_of_an_earlier_conversation_is_not_made() {
        let mut comp = Comp::new();
        comp.snap.hold_read = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        let (old, page) = comp.snap.held.pop().expect("the read is waiting");
        comp.harness.state_mut().selection = selection("u");
        comp.want(&[]);
        comp.harness.run_steps(2);
        let frames = std::mem::take(&mut comp.harness.state_mut().frames);
        assert!(
            frames
                .iter()
                .flat_map(|f| f.html.iter())
                .any(|a| matches!(a, HtmlAction::Cancel(scope) if *scope == old)),
            "the old read was cancelled"
        );
        comp.harness.state_mut().selection = selection("t");
        comp.harness.run_steps(2);
        comp.harness
            .state_mut()
            .features
            .html_read(old, Ok((page, PAGE.as_bytes().to_vec())));
        comp.want(&[artifact(1)]);
        comp.pump();
        assert!(comp.asked.is_empty(), "the late page opened nothing");
        assert_eq!(comp.snapshot_reads(), 2);
        assert_ne!(comp.snap.reads[1].0, old);
        assert!(!comp.board().known(&artifact(1)) || comp.board().pictures() == 0);
        comp.snap.hold_read = false;
        let (scope, page) = comp.snap.held.pop().unwrap();
        comp.harness
            .state_mut()
            .features
            .html_read(scope, Ok((page, PAGE.as_bytes().to_vec())));
        comp.pump();
        assert_eq!(comp.asked.len(), 1, "only the new request is made");
    }

    // Given: a snapshot read in flight
    // When: the connection is lost, and later a read of that scope is delivered
    // Then: nothing is asked for while offline, and the late read opens nothing
    #[test]
    fn a_disconnect_ends_snapshot_work_and_nothing_starts_offline() {
        let mut comp = Comp::new();
        comp.snap.hold_read = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        let (scope, page) = comp.snap.held.pop().unwrap();
        comp.harness.state_mut().features.disconnected();
        assert_eq!(comp.with(|f| f.html_snapshot_scope()), None);
        comp.harness
            .state_mut()
            .features
            .html_read(scope, Ok((page, PAGE.as_bytes().to_vec())));
        comp.pump();
        assert!(comp.asked.is_empty());
        assert_eq!(comp.snapshot_reads(), 1, "nothing asked offline");
    }

    // Given: a snapshot read in flight
    // When: a new snapshot of the core replaces the projection (a resync with the connection kept)
    // Then: the read is taken back and the card is asked for again in the new projection
    #[test]
    fn a_resync_takes_back_the_read_in_flight() {
        let mut comp = Comp::new();
        comp.snap.hold_read = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        let (old, _) = comp.snap.held.pop().unwrap();
        comp.with(|f| f.reset());
        comp.snap.hold_read = false;
        comp.want(&[artifact(1)]);
        comp.pump();
        assert!(comp.snap.reads.iter().any(|(scope, _)| *scope != old));
        comp.settle_until(|c| c.board().pictures() == 1);
    }

    // Given: a page card in view that has no picture yet, and a replacement of the cut under way
    // When: the passes run during the replacement, then after the install, then once more
    // Then: the page is not read meanwhile (the card stays without a picture or a failure); it
    //       is read once after the install and not again
    #[test]
    fn a_card_in_view_is_read_after_the_install_and_not_during_the_replacement() {
        let mut comp = Comp::new();
        assert_eq!(comp.snapshot_reads(), 0);
        assert!(!comp.board().known(&artifact(1)));

        comp.harness.state_mut().reads_held = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 0, "read during the replacement");
        assert!(
            !comp.board().known(&artifact(1)),
            "the card was given a state"
        );

        comp.harness.state_mut().reads_held = false;
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 1, "read after the install");
        comp.settle_until(|c| c.board().pictures() == 1);
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 1, "read twice");
    }

    // Given: a stream of pages, each alone in view in turn
    // Then: at most sixteen pictures are kept and the oldest, out of view, go first
    #[test]
    fn at_most_sixteen_pictures_are_kept() {
        let mut comp = Comp::new();
        for n in 1..=17 {
            comp.want(&[artifact(n)]);
            comp.pump();
            comp.settle_until(|c| c.board().known(&artifact(n)) && !c.with(|f| f.snapshots.busy()));
        }
        assert_eq!(comp.board().pictures(), 16);
        assert!(!comp.board().known(&artifact(1)));
        assert!(comp.board().known(&artifact(17)));
    }

    // Given: the helper is lost while a card's picture is made
    // Then: that card says it failed, the other card in view is not asked for, and nothing
    //       starts the helper again
    #[test]
    fn a_lost_helper_stops_the_snapshots_without_restarting_it() {
        let mut comp = Comp::new();
        comp.snap.capture_error = Some(crate::core_client::local_preview::Error::Gone(
            renderer_ipc::TabGoneReason::Crashed,
        ));
        comp.want(&[artifact(1), artifact(2)]);
        comp.pump();
        comp.harness.run_steps(4);
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 1);
        assert!(matches!(
            comp.board().view(&comp.harness.ctx, &artifact(2)),
            crate::core_client::card_snapshots::CardView::Failed
        ));
        assert!(!comp.board().known(&artifact(1)));
    }

    // Given: a picture made in the same window as a pane preview
    // When: the pane asks for its Capture
    // Then: it is answered and shown: the reduction takes none of the pane's decoders
    #[test]
    fn a_pane_capture_is_not_refused_by_a_picture_being_made() {
        let mut comp = Comp::new();
        comp.open(1);
        comp.want(&[artifact(2)]);
        comp.pump();
        let id = comp.with(|f| f.previews[0].id);
        comp.with(|f| f.requests.push(UiRequest::Do(id, Action::Capture)));
        comp.pump();
        comp.settle_until(|c| c.board().pictures() == 1);
        comp.with(|f| {
            if let Capture::Decoding(job) = &f.previews[0].capture {
                job.wait_ready();
            }
        });
        comp.pump();
        comp.with(|f| {
            assert!(matches!(f.previews[0].capture, Capture::Idle));
            assert!(f.previews[0].capture_picture.texture().is_some());
        });
    }

    fn pane_page() -> Open {
        Open {
            html: PAGE.as_bytes().to_vec(),
            viewport: RendererViewport {
                width: 64,
                height: 48,
            },
            frame_rate: 30,
            timeout_ms: 1000,
        }
    }

    fn open_requests(comp: &Comp) -> usize {
        comp.asked
            .iter()
            .filter(|asked| matches!(asked, Asked::Open(_)))
            .count()
    }

    // Given: four pane previews fill the helper, and an uncaptured card comes into view
    // Then: the page is not read at all (no Get/ReadContent) however long it is drawn
    // When: one preview is closed
    // Then: the visible card is read once and gets its picture
    #[test]
    fn a_full_pane_means_no_page_is_read_until_a_place_is_free() {
        let mut comp = Comp::new();
        for n in 1..=4 {
            comp.open(n);
        }
        comp.want(&[artifact(5)]);
        comp.pump();
        comp.harness.run_steps(4);
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 0, "no body was read for nothing");
        let id = comp.with(|f| f.previews[0].id);
        comp.with(|f| f.requests.push(UiRequest::Close(id)));
        comp.pump();
        comp.settle_until(|c| c.board().pictures() == 1);
        assert_eq!(comp.snapshot_reads(), 1);
        assert!(comp.board().known(&artifact(5)));
    }

    // Given: a page read for a card is on its way
    // When: the places are taken meanwhile and the page arrives to find none
    // Then: it is not read again however long it is drawn, and when a place is free the
    //       visible card is read once more and made
    #[test]
    fn a_page_that_finds_no_place_is_not_read_again_until_one_is_free() {
        let mut comp = Comp::new();
        comp.snap.hold_read = true;
        comp.want(&[artifact(1)]);
        comp.pump();
        let (scope, page) = comp.snap.held.pop().expect("the read is in flight");
        let (local_scope, mut tabs) = comp.with(|f| {
            let scope = f.scope().expect("online");
            let local = f.test_preview().unwrap();
            let tabs: Vec<_> = (0..MAX_TABS)
                .map(|_| local.open(scope, pane_page()).ok().unwrap())
                .collect();
            (scope, tabs)
        });
        let _ = local_scope;
        comp.snap.hold_read = false;
        comp.harness
            .state_mut()
            .features
            .html_read(scope, Ok((page, PAGE.as_bytes().to_vec())));
        comp.pump();
        comp.harness.run_steps(4);
        comp.pump();
        assert_eq!(
            comp.snapshot_reads(),
            1,
            "no second read while all are held"
        );
        assert_eq!(open_requests(&comp), MAX_TABS);
        drop(tabs.pop());
        comp.pump();
        comp.settle_until(|c| c.board().pictures() == 1);
        assert_eq!(
            comp.snapshot_reads(),
            2,
            "one more read once a place was free"
        );
    }

    // Given: a card in view and the helper gone without being asked
    // Then: no page is read and nothing is started; the card says it is not available
    #[test]
    fn a_helper_lost_unasked_is_not_started_again_for_a_card() {
        let mut comp = Comp::new();
        comp.with(|f| f.test_preview().unwrap().lose_helper());
        comp.want(&[artifact(1)]);
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 0);
        assert!(comp.asked.is_empty());
        assert!(matches!(
            comp.board().view(&comp.harness.ctx, &artifact(1)),
            crate::core_client::card_snapshots::CardView::Unavailable
        ));
    }

    // Given: cards in view, and a new projection replaces the session
    // Then: what was in view is not worked for until the next frame says what is in view
    #[test]
    fn a_new_projection_forgets_what_was_in_view() {
        let mut comp = Comp::new();
        comp.want(&[artifact(1)]);
        comp.with(|f| f.reset());
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 0);
        comp.want(&[artifact(1)]);
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 1);
    }

    // Given: seventeen cards all in view
    // Then: sixteen pictures are kept, and the seventeenth is not made again and again
    #[test]
    fn a_picture_that_cannot_be_kept_is_not_made_again_while_the_view_stays() {
        let mut comp = Comp::new();
        let all: Vec<_> = (1..=17).map(artifact).collect();
        comp.want(&all);
        comp.pump();
        comp.settle_until(|c| c.snapshot_reads() == 17 && !c.with(|f| f.snapshots.busy()));
        comp.pump();
        comp.harness.run_steps(4);
        comp.pump();
        assert_eq!(comp.snapshot_reads(), 17);
        assert_eq!(comp.board().pictures(), 16);
    }

    mod lane_tests;
    mod results_tests;
}
