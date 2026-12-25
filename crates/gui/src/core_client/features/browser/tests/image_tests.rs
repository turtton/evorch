//! Images as tabs of the View pane, driven as the dock does it: the feature drawn and
//! maintained pass after pass, the connection's side (the data requests it starts and
//! cancels, the blob it publishes) played by hand, and a decode awaited on its own thread,
//! never on a clock.
use std::collections::HashMap;

use egui::{Context, Role};
use egui_kittest::kittest::NodeT;
use workbench_protocol::{
    errors::ErrorCode,
    namespaces::browser::{
        BrowserQuery,
        data::{BlobSource, BlobStart, MediaType},
    },
    queries::Query,
};

use super::*;
use crate::core_client::{
    features::{
        FeatureError,
        data::{Blob, DataKey, DataNotice, DataPayload, DataRequest, DataSource},
    },
    transcript::artifacts::OpenArtifact,
};
use view_image::Stage;

fn reference(n: u8) -> ArtifactRef {
    ArtifactRef {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("t").unwrap(),
        artifact_id: format!("artifact-{}", format!("{n:02x}").repeat(16)),
        digest: format!("{n:02x}").repeat(32),
    }
}

fn image(n: u8) -> OpenArtifact {
    OpenArtifact {
        reference: reference(n),
        title: format!("shot-{n}.png"),
        media_type: "image/png".to_owned(),
    }
}

fn selection_of(thread: &str) -> Selection {
    Selection {
        project: Some(ProjectId::new("p").unwrap()),
        thread: Some(ThreadId::new(thread).unwrap()),
    }
}

/// What one run of passes asked of the connection.
#[derive(Default, Debug)]
struct Sent {
    actions: Vec<FeatureAction>,
    started: Vec<(u64, DataSource)>,
    cancelled: Vec<u64>,
    html: usize,
}

impl Sent {
    /// What was asked apart from the agents' observation, which is the core's and unchanged.
    fn not_observation(&self) -> Vec<&FeatureAction> {
        self.actions
            .iter()
            .filter(|a| {
                !matches!(
                    &a.request,
                    FeatureRequest::Query(Query::Browser(
                        BrowserQuery::ListAgentRuns { .. }
                            | BrowserQuery::GetAgentObservation { .. }
                            | BrowserQuery::GetAgentSubscription { .. }
                    ))
                )
            })
            .collect()
    }
}

struct Rig {
    feature: BrowserFeature,
    selection: Selection,
    cache: Cache,
    inbox: DataInbox,
    frame: FeatureFrame,
    keys: HashMap<u64, DataKey>,
    reads_held: bool,
    /// Holds the decode of `receive` back until `finish_decode` lets it go, so that no pass
    /// can end it first.
    release: Option<std::sync::mpsc::Sender<()>>,
}

impl Rig {
    fn new() -> Self {
        let mut feature = BrowserFeature::default();
        Feature::reset(&mut feature);
        Self {
            feature,
            selection: selection_of("t"),
            cache: Cache::default(),
            inbox: DataInbox::default(),
            frame: FeatureFrame::default(),
            keys: HashMap::new(),
            reads_held: false,
            release: None,
        }
    }

    /// One pass of the dock: maintain, then render.
    fn pass(&mut self, ui: &mut egui::Ui) {
        let visibility = Visibility {
            available: true,
            expanded: true,
            minimized: false,
        };
        let view = FeatureView {
            reads_held: self.reads_held,
            connected: true,
            capabilities: &[Capability::Queries, Capability::Commands],
            cache: &self.cache,
            selection: &self.selection,
        };
        let mut ctx = FeatureContext {
            feature: FeatureId::Browser,
            view,
            frame: &mut self.frame,
            data: &mut self.inbox,
        };
        self.feature.maintain(&mut ctx, visibility);
        self.feature.render(ui, &mut ctx);
    }

    fn with_context<T>(
        &mut self,
        f: impl FnOnce(&mut BrowserFeature, &mut FeatureContext<'_>) -> T,
    ) -> T {
        let view = FeatureView {
            reads_held: self.reads_held,
            connected: true,
            capabilities: &[Capability::Queries, Capability::Commands],
            cache: &self.cache,
            selection: &self.selection,
        };
        let mut ctx = FeatureContext {
            feature: FeatureId::Browser,
            view,
            frame: &mut self.frame,
            data: &mut self.inbox,
        };
        f(&mut self.feature, &mut ctx)
    }

    /// Another conversation is selected.
    fn select(&mut self, thread: &str) {
        self.selection = selection_of(thread);
        self.with_context(|feature, ctx| feature.selection_changed(ctx));
    }

    /// The connection's side of what the passes queued.
    fn settle(&mut self) -> Sent {
        let mut sent = Sent {
            actions: std::mem::take(&mut self.frame.actions),
            html: self.frame.html.drain(..).count(),
            ..Sent::default()
        };
        for action in self.frame.data.drain(..) {
            match &action.request {
                DataRequest::Start(source) => {
                    let key = self.inbox.claim(&action, source.clone()).expect("claim");
                    self.keys.insert(action.tag, key);
                    sent.started.push((action.tag, source.clone()));
                }
                DataRequest::Cancel => {
                    self.keys.remove(&action.tag);
                    if self.inbox.remove(FeatureId::Browser, action.tag) {
                        sent.cancelled.push(action.tag);
                        // The connection says so too; the feature ignores it by tag.
                        self.feature.data(action.tag, DataNotice::Cancelled);
                    }
                }
            }
        }
        sent
    }

    /// The core's blob for the data request `tag`.
    fn publish(&mut self, tag: u64, of: &ArtifactRef, media: MediaType, bytes: Vec<u8>) {
        let digest = BlobStart::artifact_digest(&of.digest).unwrap();
        let start = BlobStart {
            core_epoch: 1,
            transfer_id: 1,
            source: BlobSource::Artifact,
            media_type: media,
            total_bytes: bytes.len() as u64,
            digest,
        };
        assert!(
            self.inbox
                .publish(self.keys[&tag], DataPayload::Blob(Blob { start, bytes }))
        );
        self.feature.data(tag, DataNotice::Ready);
    }

    fn stage(&self, at: usize) -> &Stage {
        &self.feature.images.tabs[at].stage
    }
}

type Screen = Harness<'static, Rig>;

fn screen_of(rig: Rig, size: egui::Vec2) -> Screen {
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(size)
        .build_ui_state(|ui, rig: &mut Rig| rig.pass(ui), rig)
}

fn screen() -> Screen {
    screen_of(Rig::new(), SIZE)
}

fn frames(screen: &mut Screen) -> Sent {
    screen.run_steps(3);
    screen.state_mut().settle()
}

/// Opens image `n` and has its bytes arrive; leaves the decode to the caller.
fn receive(screen: &mut Screen, n: u8, bytes: Vec<u8>) -> u64 {
    screen.state_mut().feature.open_image(image(n));
    let sent = frames(screen);
    let [(tag, DataSource::Artifact(asked))] = sent.started.as_slice() else {
        panic!("one artifact read was started: {sent:?}");
    };
    assert_eq!(*asked, reference(n));
    let tag = *tag;
    if !screen.state().feature.images.decode_is_held() {
        let release = screen.state_mut().feature.images.hold_next_decode();
        screen.state_mut().release = Some(release);
    }
    screen
        .state_mut()
        .publish(tag, &reference(n), MediaType::Png, bytes);
    screen.run_steps(2);
    tag
}

fn finish_decode(screen: &mut Screen) {
    let ctx: Context = screen.ctx.clone();
    screen.state_mut().release = None;
    screen.state_mut().feature.images.finish_decode(&ctx);
    screen.run_steps(3);
}

/// Opens image `n` of `width`x`height` and runs it to the picture on screen.
fn show(screen: &mut Screen, n: u8, width: u32, height: u32) {
    receive(screen, n, png(width, height));
    finish_decode(screen);
    assert!(matches!(screen.state().stage(0), Stage::Shown { .. }));
}

fn image_rect(screen: &Screen) -> Rect {
    let rects: Vec<Rect> = screen
        .query_all_by_role(Role::Image)
        .map(|node| node.rect())
        .collect();
    assert_eq!(rects.len(), 1, "one picture is on screen: {rects:?}");
    rects[0]
}

// Given: an image opened from a card
// Then: the data plane is asked for that artifact by reference, once, and the core is asked
//       for no page and no query (the agents' observation apart)
#[test]
fn opening_an_image_reads_it_by_reference_and_nothing_else() {
    let mut screen = screen();
    screen.state_mut().feature.open_image(image(1));
    let sent = frames(&mut screen);
    assert!(matches!(
        sent.started.as_slice(),
        [(_, DataSource::Artifact(asked))] if *asked == reference(1)
    ));
    assert_eq!(sent.html, 0, "no page is read");
    assert!(sent.not_observation().is_empty(), "{sent:?}");
    assert!(matches!(screen.state().stage(0), Stage::Receiving { .. }));
    // A second pass asks for nothing more.
    let again = frames(&mut screen);
    assert!(again.started.is_empty());
}

// Given: the bytes of the image have arrived
// Then: the slot is released when they are taken, the picture shows after its decode with the
//       kind, the size and the zoom, and a small one is at 100% in the middle of the area
#[test]
fn the_bytes_are_released_decoded_and_shown_at_a_hundred_percent() {
    let mut screen = screen();
    let tag = receive(&mut screen, 1, png(24, 24));
    let sent = frames(&mut screen);
    assert_eq!(
        sent.cancelled,
        [tag],
        "the slot goes once the bytes are taken"
    );
    assert!(matches!(screen.state().stage(0), Stage::Decoding { .. }));
    finish_decode(&mut screen);
    screen.get_by_label_contains("image/png · ");
    screen.get_by_label("100%");
    screen.get_by_label("Zoom in");
    screen.get_by_label("Zoom out");
    assert!(
        screen
            .get_by_label("Fit to pane")
            .accesskit_node()
            .is_disabled(),
        "fitted already, so Fit has nothing to do"
    );
    let rect = image_rect(&screen);
    assert!((rect.width() - 24.0).abs() < 0.5, "{rect:?}");
    assert!((rect.center().x - SIZE.x / 2.0).abs() < 1.5, "{rect:?}");
    assert!(rect.bottom() <= SIZE.y);
    // The pane shows what was opened, in Preview.
    assert_eq!(screen.state().feature.mode, ViewMode::Preview);
}

// Given: an image larger than the area
// Then: it is fitted inside it with its proportions, and the pane does not scroll
#[test]
fn a_large_image_fits_the_area_in_proportion() {
    let mut screen = screen();
    show(&mut screen, 1, 1200, 600);
    let rect = image_rect(&screen);
    assert!(
        (rect.width() / rect.height() - 2.0).abs() < 0.03,
        "{rect:?}"
    );
    assert!(
        rect.width() <= SIZE.x && rect.bottom() <= SIZE.y,
        "{rect:?}"
    );
    assert!(rect.width() < 1200.0);
    assert!(
        (1..100).any(|percent| screen.query_by_label(&format!("{percent}%")).is_some()),
        "the zoom is shown while fitted, below 100%"
    );
}

// Given: the area left under the tools is lower than a page may be (the least a page keeps is
//        64 points) but still positive
// Then: a picture that fits it is at 100%, in the middle, and nothing is drawn below the area
#[test]
fn a_small_image_in_a_very_low_area_is_not_given_room_it_does_not_need() {
    for height in [150.0, 160.0, 170.0, 180.0] {
        let mut screen = screen_of(Rig::new(), egui::vec2(640.0, height));
        show(&mut screen, 1, 24, 24);
        let rect = image_rect(&screen);
        assert!((rect.width() - 24.0).abs() < 0.5, "{height}: {rect:?}");
        assert!(rect.bottom() <= height, "{height}: {rect:?}");
    }
}

// Given: an image shown fitted
// When: Zoom in is pressed, Ctrl+wheel (a zoom event) is sent, and Fit is pressed
// Then: the zoom is 125%, then the event's factor applies, and Fit returns to the fitted size
#[test]
fn the_zoom_follows_the_buttons_the_wheel_and_fit() {
    let mut screen = screen();
    show(&mut screen, 1, 200, 100);
    screen.get_by_label("Zoom in").click();
    screen.run_steps(3);
    screen.get_by_label("125%");
    assert!(
        !screen
            .get_by_label("Fit to pane")
            .accesskit_node()
            .is_disabled(),
        "Fit is offered once the zoom was chosen"
    );
    let rect = image_rect(&screen);
    screen.event(Event::PointerMoved(rect.center()));
    screen.run_steps(2);
    screen.event(Event::Zoom(2.0));
    screen.run_steps(3);
    screen.get_by_label("250%");
    screen.get_by_label("Fit to pane").click();
    screen.run_steps(3);
    screen.get_by_label("100%");
    // The image is as it was fitted (200 wide, in the middle).
    assert!((image_rect(&screen).width() - 200.0).abs() < 0.5);
}

// Given: a 400x200 image at 100% in an area 500 wide
// When: Ctrl+wheel doubles it about the middle of the area
// Then: the image is scrolled by 150 points: its left edge is 150 left of the area's
#[test]
fn zooming_about_the_middle_scrolls_by_the_margin_that_centering_gave() {
    let mut screen = screen_of(Rig::new(), egui::vec2(500.0, 480.0));
    show(&mut screen, 1, 400, 200);
    let before = image_rect(&screen);
    let area_left = before.left() - 50.0;
    let middle = pos2(area_left + 250.0, before.center().y);
    screen.event(Event::PointerMoved(middle));
    screen.run_steps(2);
    screen.event(Event::Zoom(2.0));
    screen.run_steps(3);
    let after = image_rect(&screen);
    assert!((after.width() - 800.0).abs() < 1.0, "{after:?}");
    assert!(
        (after.left() - (area_left - 150.0)).abs() < 1.0,
        "{after:?}"
    );
}

/// The point of the image (in image pixels) under `at`.
fn under(rect: Rect, scale: f32, at: egui::Pos2) -> egui::Vec2 {
    (at - rect.min) / scale
}

// Given: an image zoomed beyond the area
// When: the pointer is on a point of the image and the zoom changes, also after the area was
//       scrolled by the wheel
// Then: the point stays under the pointer (within a pixel)
#[test]
fn the_point_under_the_pointer_stays_under_it_when_zooming() {
    let mut screen = screen_of(Rig::new(), egui::vec2(500.0, 480.0));
    show(&mut screen, 1, 400, 200);
    let before = image_rect(&screen);
    let at = before.min + egui::vec2(300.0, 100.0);
    screen.event(Event::PointerMoved(at));
    screen.run_steps(2);
    let point = under(before, 1.0, at);
    screen.event(Event::Zoom(2.5));
    screen.run_steps(3);
    let after = image_rect(&screen);
    let moved = under(after, 2.5, at) - point;
    assert!(moved.x.abs() < 1.0 && moved.y.abs() < 1.0, "{moved:?}");

    // Scroll inside the area, then zoom again at the same place.
    screen.event(Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(-60.0, 0.0),
        modifiers: Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    });
    for _ in 0..8 {
        screen.run_steps(5);
    }
    let scrolled = image_rect(&screen);
    assert!(
        (scrolled.left() - after.left()).abs() > 10.0,
        "the wheel scrolled the image"
    );
    let point = under(scrolled, 2.5, at);
    screen.event(Event::Zoom(1.25));
    screen.run_steps(3);
    let then = image_rect(&screen);
    let moved = under(then, 2.5 * 1.25, at) - point;
    assert!(moved.x.abs() < 1.0 && moved.y.abs() < 1.0, "{moved:?}");
}

// Given: two image tabs
// When: the first is zoomed and the second is chosen, then the first again
// Then: the first keeps its zoom; opening it again from a card returns it to fitted
#[test]
fn a_tab_keeps_its_zoom_until_it_is_opened_again() {
    let mut screen = screen();
    show(&mut screen, 1, 200, 100);
    screen.get_by_label("Zoom in").click();
    screen.run_steps(3);
    screen.get_by_label("125%");
    receive(&mut screen, 2, png(100, 100));
    finish_decode(&mut screen);
    screen.get_by_label("100%");
    screen.get_by_label("shot-1.png").click();
    screen.run_steps(3);
    screen.get_by_label("125%");
    screen.state_mut().feature.open_image(image(1));
    frames(&mut screen);
    screen.get_by_label("100%");
}

// Given: a decode in work for a tab
// When: the tab is closed, then the thread ends
// Then: the late result is not shown, no texture is made, and the next image waits for the
//       thread to end before its decode starts
#[test]
fn a_decode_that_nobody_waits_for_is_dropped_and_the_next_one_waits_for_it() {
    let mut screen = screen();
    let release = screen.state_mut().feature.images.hold_next_decode();
    receive(&mut screen, 1, png(8, 8));
    assert!(matches!(screen.state().stage(0), Stage::Decoding { .. }));
    let id = screen.state().feature.images.tabs[0].id;
    let request = UiRequest::Close(id);
    screen.state_mut().feature.requests.push(request);
    screen.run_steps(3);
    assert!(screen.state().feature.images.tabs.is_empty());
    // Another image arrives while the thread of the closed one still runs.
    screen.state_mut().feature.open_image(image(2));
    let sent = frames(&mut screen);
    assert!(
        sent.started.is_empty(),
        "no decode and no read beside the old one"
    );
    drop(release);
    screen.state_mut().feature.images.join_decode();
    let sent = frames(&mut screen);
    assert_eq!(sent.started.len(), 1, "{sent:?}");
    assert_eq!(screen.state().feature.images.texture_count(), 0);
    assert!(!screen.state().feature.images.decoding());
}

// Given: an image being received
// When: another conversation is selected
// Then: its tab goes and the data request is cancelled
#[test]
fn another_conversation_ends_the_tab_and_cancels_the_request() {
    let mut screen = screen();
    screen.state_mut().feature.open_image(image(1));
    let sent = frames(&mut screen);
    let tag = sent.started[0].0;
    screen.state_mut().select("other");
    let sent = frames(&mut screen);
    assert_eq!(sent.cancelled, [tag]);
    assert!(screen.state().feature.images.tabs.is_empty());
}

// Given: an image waiting for its bytes, one being decoded, one on screen
// When: a new snapshot replaces the projection
// Then: each is lost with "Open again" (nothing is cancelled: the actor dropped the requests),
//       a late decode is not shown and its texture is never made, and the texture of the one
//       on screen is freed
#[test]
fn a_new_snapshot_loses_every_image_and_frees_what_was_decoded() {
    let mut screen = screen();
    show(&mut screen, 1, 8, 8);
    let textures = |screen: &Screen| screen.ctx.tex_manager().read().num_allocated();
    let with_picture = textures(&screen);
    let release = screen.state_mut().feature.images.hold_next_decode();
    receive(&mut screen, 2, png(8, 8));
    screen.state_mut().feature.open_image(image(3));
    frames(&mut screen);
    // Tab 3 waits behind the decode of tab 2: nothing is being received yet.
    assert!(matches!(screen.state().stage(1), Stage::Decoding { .. }));
    assert!(matches!(screen.state().stage(2), Stage::Waiting));
    screen.state_mut().feature.reset();
    screen.state_mut().inbox.reset(FeatureId::Browser);
    let sent = frames(&mut screen);
    assert!(sent.cancelled.is_empty(), "{sent:?}");
    for at in 0..3 {
        assert!(matches!(screen.state().stage(at), Stage::Lost(_)), "{at}");
    }
    assert!(
        textures(&screen) < with_picture,
        "the picture's texture is freed"
    );
    screen.get_all_by_label("Open again").count();
    // The decode that was running ends without a result for anyone and a new read starts
    // only afterwards, with a new tag.
    screen
        .get_all_by_label("Open again")
        .next()
        .unwrap()
        .click();
    screen.run_steps(3);
    assert!(screen.state_mut().settle().started.is_empty());
    drop(release);
    screen.state_mut().feature.images.join_decode();
    let sent = frames(&mut screen);
    assert_eq!(sent.started.len(), 1, "{sent:?}");
    assert_eq!(screen.state().feature.images.texture_count(), 0);
}

// Given: an image being received when the snapshot comes
// Then: it is lost, and Open again reads it with a new tag
#[test]
fn an_image_lost_in_a_snapshot_is_read_again_only_when_asked() {
    let mut screen = screen();
    screen.state_mut().feature.open_image(image(1));
    let first = frames(&mut screen).started[0].0;
    screen.state_mut().feature.reset();
    screen.state_mut().inbox.reset(FeatureId::Browser);
    assert!(
        frames(&mut screen).started.is_empty(),
        "nothing is read by itself"
    );
    screen.get_by_label_contains("reloaded");
    screen.get_by_label("Open again").click();
    let sent = frames(&mut screen);
    let [(tag, _)] = sent.started.as_slice() else {
        panic!("{sent:?}");
    };
    assert!(*tag > first, "a tag is not reused");
}

// Given: an image on screen
// When: the connection ends
// Then: it is lost with the words for a lost connection
#[test]
fn a_disconnect_loses_the_images() {
    let mut screen = screen();
    show(&mut screen, 1, 8, 8);
    screen.state_mut().feature.disconnected();
    screen.run_steps(3);
    assert!(matches!(screen.state().stage(0), Stage::Lost(why) if why == LOST_CONNECTION));
    screen.get_by_label("Open again");
    assert!(screen.query_by_label(DEFAULT_APP).is_none());
}

const DEFAULT_APP: &str = "Open shot-1.png in default app";

// Given: an image on screen
// When: its "Open in default app" is pressed
// Then: the request for that artifact is accepted (the dock's next pass reads it)
#[test]
fn a_shown_image_offers_the_default_app_and_a_press_asks_for_it() {
    let mut screen = screen();
    show(&mut screen, 1, 24, 24);
    screen.get_by_label_contains("image/png");
    assert!(screen.state().feature.external.waiting().is_none());
    screen.get_by_label(DEFAULT_APP).click();
    screen.run_steps(2);
    assert_eq!(
        screen.state().feature.external.waiting(),
        Some(&image(1)),
        "the artifact of the tab is asked for"
    );
}

// Given: an image while it is read or decoded, and in the stages that end it
// Then: no "Open in default app" is offered: only a shown image, which was verified and
//       decoded, can be handed over from its row
#[test]
fn only_a_shown_image_offers_the_default_app() {
    let mut screen = screen();
    screen.state_mut().feature.open_image(image(1));
    frames(&mut screen);
    assert!(matches!(screen.state().stage(0), Stage::Receiving { .. }));
    assert!(screen.query_by_label(DEFAULT_APP).is_none(), "receiving");

    let mut screen = self::screen();
    receive(&mut screen, 1, png(24, 24));
    assert!(matches!(screen.state().stage(0), Stage::Decoding { .. }));
    assert!(screen.query_by_label(DEFAULT_APP).is_none(), "decoding");
    finish_decode(&mut screen);
    screen.get_by_label(DEFAULT_APP);

    let lost = failed_with(DataNotice::Cancelled);
    assert!(matches!(lost.state().stage(0), Stage::Lost(_)));
    assert!(lost.query_by_label(DEFAULT_APP).is_none(), "lost");
    let failed = failed_with(DataNotice::Failed(FeatureError::new(
        "data source or control epoch mismatch",
    )));
    assert!(matches!(failed.state().stage(0), Stage::Failed(_)));
    assert!(failed.query_by_label(DEFAULT_APP).is_none(), "failed");
}

// Given: an image on screen and another request that is still before its hand-over
// When: the button is pressed
// Then: it is declined with the words for a busy place, said once in the status line's inbox
#[test]
fn a_press_that_is_declined_is_said_once() {
    let mut screen = screen();
    show(&mut screen, 1, 24, 24);
    let window = screen.ctx.clone();
    screen
        .state_mut()
        .feature
        .request_external(image(2), &window)
        .unwrap();
    screen.get_by_label(DEFAULT_APP).click();
    screen.run_steps(2);
    let note = screen.state_mut().feature.take_external_notice();
    assert!(
        matches!(&note, Some((words, false)) if words.contains("still being prepared")),
        "{note:?}"
    );
    assert_eq!(screen.state().feature.external.waiting(), Some(&image(2)));
    assert!(screen.state_mut().feature.take_external_notice().is_none());
}

/// An image whose request failed with `error`, shown after three passes.
fn failed_with(notice: DataNotice) -> Screen {
    let mut screen = screen();
    screen.state_mut().feature.open_image(image(1));
    let tag = frames(&mut screen).started[0].0;
    screen.state_mut().feature.data(tag, notice);
    screen.run_steps(3);
    screen
}

// Given: the reasons an image cannot be loaded
// Then: what another try may repair is Lost with Open again, the rest is Failed without it
#[test]
fn what_another_try_cannot_repair_offers_no_open_again() {
    let mismatch = failed_with(DataNotice::Failed(FeatureError::new(
        "data source or control epoch mismatch",
    )));
    assert!(matches!(mismatch.state().stage(0), Stage::Failed(_)));
    assert!(mismatch.query_by_label("Open again").is_none());

    let gone = failed_with(DataNotice::Failed(
        FeatureError::new("gone").with_code(ErrorCode::NotFound),
    ));
    assert!(matches!(gone.state().stage(0), Stage::Failed(_)));
    assert!(gone.query_by_label("Open again").is_none());

    for notice in [
        DataNotice::Failed(FeatureError::new("disconnected")),
        DataNotice::Cancelled,
    ] {
        let lost = failed_with(notice);
        assert!(matches!(lost.state().stage(0), Stage::Lost(_)));
        lost.get_by_label("Open again");
    }

    let busy = failed_with(DataNotice::Failed(
        FeatureError::new("busy").with_code(ErrorCode::Busy),
    ));
    assert!(matches!(busy.state().stage(0), Stage::Lost(_)));
    busy.get_by_label_contains("Open it again in a moment");
    busy.get_by_label("Open again");
}

// Given: bytes that are not the artifact asked for
// Then: nothing is decoded and the tab is Failed without Open again
#[test]
fn bytes_that_do_not_match_the_reference_are_never_decoded() {
    // A digest that is not the reference's.
    let mut screen = screen();
    screen.state_mut().feature.open_image(image(1));
    let tag = frames(&mut screen).started[0].0;
    screen
        .state_mut()
        .publish(tag, &reference(2), MediaType::Png, png(8, 8));
    screen.run_steps(3);
    assert!(matches!(screen.state().stage(0), Stage::Failed(_)));
    assert!(!screen.state().feature.images.decoding());
    assert!(screen.query_by_label("Open again").is_none());

    // The right bytes of another kind than the card said.
    let mut screen = screen_of(Rig::new(), SIZE);
    screen.state_mut().feature.open_image(image(1));
    let tag = frames(&mut screen).started[0].0;
    screen
        .state_mut()
        .publish(tag, &reference(1), MediaType::Jpeg, png(8, 8));
    screen.run_steps(3);
    assert!(matches!(screen.state().stage(0), Stage::Failed(_)));
    assert!(!screen.state().feature.images.decoding());
}

// Given: a texture side limit of 1024 and an image of 2048x1024
// Then: the texture is at most 1024 on a side (the device refuses a larger one) and the
//       original size is kept, so the fit and the zoom follow the image as stored
#[test]
fn a_picture_larger_than_the_device_allows_is_reduced_but_keeps_its_size() {
    let mut screen = screen_of(Rig::new(), egui::vec2(900.0, 480.0));
    screen.input_mut().max_texture_side = Some(1024);
    screen.run_steps(1);
    show(&mut screen, 1, 2048, 1024);
    let Stage::Shown {
        texture, original, ..
    } = screen.state().stage(0)
    else {
        unreachable!()
    };
    let [w, h] = texture.resolution();
    assert!(w <= 1024 && h <= 1024, "{w}x{h}");
    assert_eq!(*original, egui::vec2(2048.0, 1024.0));
    // Fitted by its original size: 2:1, inside the area.
    let rect = image_rect(&screen);
    assert!(
        (rect.width() / rect.height() - 2.0).abs() < 0.03,
        "{rect:?}"
    );
    assert!(rect.width() <= 900.0);
}

// Given: four images open
// When: a fifth is opened
// Then: it says why it is not, and the four stay
#[test]
fn a_fifth_image_is_refused_with_the_reason() {
    let mut screen = screen();
    for n in 1..=4 {
        screen.state_mut().feature.open_image(image(n));
    }
    frames(&mut screen);
    screen.state_mut().feature.open_image(image(5));
    frames(&mut screen);
    assert_eq!(screen.state().feature.images.tabs.len(), 4);
    screen.get_by_label_contains("Up to 4 images can be open at once");
}

// Given: the same image opened twice
// Then: there is one tab
#[test]
fn the_same_image_is_one_tab() {
    let mut screen = screen();
    screen.state_mut().feature.open_image(image(1));
    screen.state_mut().feature.open_image(image(1));
    frames(&mut screen);
    assert_eq!(screen.state().feature.images.tabs.len(), 1);
}
