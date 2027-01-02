//! The View pane as the whole window drives it: the cards' split button opens a page or an
//! image in it, what it shows fills the pane, and its modes and its empty states.
use std::collections::HashMap;

use egui::Role;
use egui_kittest::kittest::NodeT;
use workbench_protocol::{
    ids::RunId,
    namespaces::{
        artifacts::ArtifactRef,
        browser::{
            BrowserQuery, BrowserReply,
            data::{BlobSource, BlobStart, MediaType},
            observation::{ObservationReply, ObservationScope},
        },
    },
};

use super::english_panes::{Renderer, reference};
use super::*;
use crate::core_client::features::data::{
    Blob, DataKey, DataNotice, DataPayload, DataRequest, DataSource,
};

const SIZE: egui::Vec2 = egui::vec2(1440.0, 900.0);

fn shot() -> ArtifactRef {
    reference(2)
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    image::RgbaImage::from_fn(width, height, |x, y| {
        image::Rgba([(x * 255 / width) as u8, (y * 255 / height) as u8, 160, 255])
    })
    .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
    .unwrap();
    out
}

fn scope(run: &str) -> ObservationScope {
    ObservationScope {
        project: ProjectId::new("proj-1").unwrap(),
        thread: ThreadId::new("thr-1").unwrap(),
        run: RunId::new(run).unwrap(),
        incarnation: RunId::new("inc-1").unwrap(),
        core_epoch: 7,
        browser_generation: 1,
        page_generation: 1,
    }
}

/// The core's side of the window: the artifacts it serves, the agents' pages it lists, the
/// image it publishes by reference, and the renderer the window runs a page in.
struct Core {
    renderer: Renderer,
    keys: HashMap<u64, DataKey>,
    /// The runs of the conversation with an agent page open.
    runs: Vec<&'static str>,
    /// What the core sends for the image instead of a picture, when set.
    bytes: Option<Vec<u8>>,
}

impl Core {
    fn new(runs: &[&'static str]) -> Self {
        Self {
            renderer: Renderer::default(),
            keys: HashMap::new(),
            runs: runs.to_vec(),
            bytes: None,
        }
    }

    fn serve(&mut self, shared: &mut Shared, action: Action) {
        match action {
            Action::Data(data) => match &data.request {
                DataRequest::Start(source @ DataSource::Artifact(_)) => {
                    let DataSource::Artifact(of) = &source else {
                        unreachable!()
                    };
                    assert_eq!(*of, shot(), "only the image is read through the data plane");
                    let key = shared.features.data.claim(&data, source.clone()).unwrap();
                    self.keys.insert(data.tag, key);
                    let bytes = self.bytes.clone().unwrap_or_else(|| png(1600, 900));
                    let start = BlobStart {
                        core_epoch: 1,
                        transfer_id: 1,
                        source: BlobSource::Artifact,
                        media_type: MediaType::Png,
                        total_bytes: bytes.len() as u64,
                        digest: BlobStart::artifact_digest(&of.digest).unwrap(),
                    };
                    assert!(
                        shared
                            .features
                            .data
                            .publish(key, DataPayload::Blob(Blob { start, bytes }))
                    );
                    shared
                        .features
                        .data_notice(data.feature, data.tag, DataNotice::Ready);
                }
                DataRequest::Cancel => {
                    self.keys.remove(&data.tag);
                    shared.features.data.remove(data.feature, data.tag);
                }
                other => panic!("a data request of the View pane: {other:?}"),
            },
            Action::Feature(FeatureAction {
                feature: FeatureId::Browser,
                tag,
                request: FeatureRequest::Query(Query::Browser(BrowserQuery::ListAgentRuns { .. })),
            }) => {
                let reply = FeatureReply::Query(Ok(QueryReply::Browser(
                    BrowserReply::AgentObservation(ObservationReply::Runs {
                        scopes: self.runs.iter().map(|run| scope(run)).collect(),
                    }),
                )));
                shared.features.reply(FeatureId::Browser, tag, reply);
            }
            other => self.renderer.serve(shared, other),
        }
    }

    fn run(&mut self, screen: &mut Screen) {
        screen.serve(&mut |shared, action| self.serve(shared, action));
        #[cfg(target_os = "linux")]
        self.renderer.play(&mut screen.shared.lock().unwrap());
        screen.serve(&mut |shared, action| self.serve(shared, action));
    }

    /// Runs the passes, then waits for the decode of the image on its thread, and shows it.
    fn run_to_the_picture(&mut self, screen: &mut Screen) {
        self.run(screen);
        let ctx = screen.harness.ctx.clone();
        screen
            .shared
            .lock()
            .unwrap()
            .features
            .browser_mut()
            .unwrap()
            .finish_image_decode(&ctx);
        self.run(screen);
    }
}

fn artifacts_row() -> CommittedMessage {
    view(json!({
        "thread": "thr-1", "run": "run-1", "index": "9", "role": "artifacts",
        "content": {"type": "inline", "payload": {"text": ""}},
        "presentation": {"title": "Results", "artifacts": [
            {
                "artifact_id": format!("artifact-{}", "01".repeat(16)),
                "digest": "01".repeat(32), "title": "Login report", "media_type": "text/html",
            },
            {
                "artifact_id": format!("artifact-{}", "02".repeat(16)),
                "digest": "02".repeat(32), "title": "Shot", "media_type": "image/png",
            },
        ]},
    }))
}

/// thr-1 whose newest message presents a page and an image, with a renderer the test plays and
/// the View tab brought to the front.
fn window(core: &mut Core) -> Screen {
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let mut screen = screen_from(SIZE, local, |shared| {
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        shared
            .cache
            .history
            .insert("thr-1".into(), vec![artifacts_row()]);
    });
    screen.settle();
    screen.browser_online(true);
    screen.harness.run_steps(2);
    core.run(&mut screen);
    screen
}

fn view_tab_front(screen: &Screen) -> bool {
    screen.harness.query_by_label("Show Preview").is_some()
}

#[cfg(target_os = "linux")]
#[test]
fn floating_view_restores_on_open_and_toggle() {
    let mut core = Core::new(&[]);
    let mut screen = window(&mut core);
    let dock = &mut screen.harness.state_mut().dock;
    let path = dock
        .find_tab(&CoreTab::Feature(FeatureId::Browser))
        .unwrap();
    let surface = dock.detach_tab(
        path,
        egui::Rect::from_min_size(egui::pos2(850., 120.), egui::vec2(660., 590.)),
    );
    let leaf = |screen: &Screen| {
        let root = screen.harness.state().dock[surface].root_node().unwrap();
        (root.rect().unwrap(), root.is_collapsed())
    };
    let toggle = |screen: &mut Screen| {
        let pos = leaf(screen).0.min + egui::vec2(12., 12.);
        screen.harness.event(egui::Event::PointerMoved(pos));
        for pressed in [true, false] {
            screen.harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
        }
        screen.harness.run_steps(6);
    };
    screen.harness.run_steps(6);
    let normal = leaf(&screen).0.size();
    let tab = screen.harness.get_by_label("View tab").rect();
    let ctx = &screen.harness.ctx;
    let bar = crate::theme::dock::dock_style(&ctx.style_of(ctx.theme())).tab_bar;
    let expected_width = (tab.right() - leaf(&screen).0.left() + bar.inner_margin.rightf()).ceil();
    toggle(&mut screen);
    let (small, collapsed) = leaf(&screen);
    screen.capture("collapsed");
    assert!(collapsed);
    assert_eq!(small.size(), egui::vec2(expected_width, bar.height));
    assert_eq!(
        screen.harness.get_by_label("View tab").rect().width(),
        tab.width()
    );
    screen
        .harness
        .get_by_label("Open Login report in View")
        .click();
    core.run(&mut screen);
    screen.harness.run_steps(6);
    screen.capture("revealed");
    let expanded = |screen: &Screen| {
        let (rect, collapsed) = leaf(screen);
        assert!(!collapsed);
        assert_eq!(rect.size(), normal);
        assert!(view_tab_front(screen));
    };
    expanded(&screen);
    screen.harness.get_by_label("Capture");
    toggle(&mut screen);
    assert_eq!(leaf(&screen), (small, true));
    toggle(&mut screen);
    expanded(&screen);

    toggle(&mut screen);
    screen.harness.get_by_label("Open Shot in View").click();
    core.run_to_the_picture(&mut screen);
    expanded(&screen);
    screen.harness.get_by_label("Fit to pane");
}

fn live_stage(screen: &Screen) -> Option<String> {
    let mut shared = screen.shared.lock().unwrap();
    shared.features.browser_mut().and_then(|browser| {
        browser
            .inline_view()
            .map(|view| format!("{:?}", view.stage))
    })
}

// Given: a card with a page and an image, the View tab behind another
// When: "Open Shot in View" is pressed, then the caret and "Open in Artifacts"
// Then: the first brings the View pane forward with the image fitted in it, with its zoom;
//       the second brings the Artifacts pane forward instead
#[test]
fn the_cards_split_button_opens_an_image_in_view_or_in_artifacts() {
    let mut core = Core::new(&[]);
    let mut screen = window(&mut core);
    assert!(!view_tab_front(&screen));
    screen.capture("cards");
    screen
        .harness
        .get_by_label("More ways to open Login report")
        .click();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("Open Login report in default app");
    screen.capture("view-menu-page");
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Open Shot in View").click();
    core.run_to_the_picture(&mut screen);
    assert!(view_tab_front(&screen));
    screen.harness.get_by_label("Zoom in");
    screen.harness.get_by_label("Fit to pane");
    screen.capture("view-image");
    for _ in 0..4 {
        screen.harness.get_by_label("Zoom in").click();
        screen.harness.run_steps(3);
    }
    screen.capture("view-image-zoomed");
    screen.harness.get_by_label("Fit to pane").click();
    screen.harness.run_steps(3);

    screen
        .harness
        .get_by_label("More ways to open Shot")
        .click();
    screen.harness.run_steps(3);
    screen.capture("view-menu-image");
    screen.harness.get_by_label("Open in Artifacts").click();
    core.run(&mut screen);
    assert!(
        !view_tab_front(&screen),
        "the Artifacts pane took the front"
    );
}

/// The system's side of "Open in default app": the bytes of each file the worker hands over.
fn system_of(screen: &Screen, dir: &std::path::Path) -> std::sync::mpsc::Receiver<Vec<u8>> {
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .browser_mut()
        .expect("the browser feature")
        .use_test_portal(dir)
}

// Given: a card with an image, and the View pane with that image shown
// When: "Open in default app" is chosen in the card's caret menu, then pressed in the image's row
// Then: each time the system is given the image's own bytes, once, in a file named by its type
#[test]
fn an_image_goes_to_the_default_app_from_the_cards_menu_and_from_the_view_row() {
    let mut core = Core::new(&[]);
    let mut screen = window(&mut core);
    let dir = tempfile::tempdir().unwrap();
    let system = system_of(&screen, dir.path());
    screen
        .harness
        .get_by_label("More ways to open Shot")
        .click();
    screen.harness.run_steps(3);
    screen.capture("view-menu-image-default-app");
    screen
        .harness
        .get_by_label("Open Shot in default app")
        .click();
    core.run(&mut screen);
    assert_eq!(system.recv().unwrap(), png(1600, 900));
    assert!(!view_tab_front(&screen), "the View pane was not opened");

    screen.harness.get_by_label("Open Shot in View").click();
    core.run_to_the_picture(&mut screen);
    assert!(view_tab_front(&screen));
    screen.capture("view-image-default-app");
    screen
        .harness
        .get_by_label("Open Shot in default app")
        .click();
    core.run(&mut screen);
    assert_eq!(system.recv().unwrap(), png(1600, 900));
    assert!(system.try_recv().is_err(), "once each");
    let files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files.iter().all(|name| name.ends_with(".png")), "{files:?}");
}

// Given: a core whose bytes for the image are not an image
// When: "Open in default app" is chosen on the card
// Then: nothing reaches the system and the status line says why
#[test]
fn bytes_that_are_not_the_image_are_refused_in_the_status_line() {
    let mut core = Core::new(&[]);
    core.bytes = Some(b"<!doctype html><p>not a picture</p>".to_vec());
    let mut screen = window(&mut core);
    let dir = tempfile::tempdir().unwrap();
    let system = system_of(&screen, dir.path());
    screen
        .harness
        .get_by_label("More ways to open Shot")
        .click();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("Open Shot in default app")
        .click();
    core.run(&mut screen);
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label_contains("was not opened in the default app");
    screen.capture("status-image-mismatch");
    assert!(system.try_recv().is_err());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

// Given: the page of a card running in place (the live page)
// When: "Open Shot in View" is pressed on the image of the same card
// Then: the live page ends (the card shows its still picture again) and the image is shown
#[cfg(target_os = "linux")]
#[test]
fn opening_an_image_in_view_ends_the_live_page_first() {
    let mut core = Core::new(&[]);
    let mut screen = window(&mut core);
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    core.run(&mut screen);
    screen.harness.get_by_label("Live preview of Login report");
    assert_eq!(live_stage(&screen).as_deref(), Some("Live"));

    screen.harness.get_by_label("Open Shot in View").click();
    core.run_to_the_picture(&mut screen);
    assert!(live_stage(&screen).is_none());
    assert!(
        screen
            .harness
            .query_by_label("Live preview of Login report")
            .is_none()
    );
    screen.harness.get_by_label("Zoom in");
}

// Given: a card with a page, a renderer in the window, and the live page of the card
// When: "Open Login report in View" is pressed
// Then: the live page ends and the pane runs the page with its tools and results
#[cfg(target_os = "linux")]
#[test]
fn opening_a_page_in_view_ends_the_live_page_and_shows_its_tools() {
    let mut core = Core::new(&[]);
    let mut screen = window(&mut core);
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    core.run(&mut screen);
    assert_eq!(live_stage(&screen).as_deref(), Some("Live"));

    screen
        .harness
        .get_by_label("Open Login report in View")
        .click();
    core.run(&mut screen);
    assert!(live_stage(&screen).is_none());
    screen.harness.get_by_label("Capture");
    screen.capture("view-page-fill");
    screen.harness.get_by_label("Notices").click();
    core.run(&mut screen);
    screen.harness.get_by_label("Page notices");
    screen.capture("view-page");
}

// Given: the default dock, no artifact open
// Then: the pane is named View (its tab, its menu entry), and says "Nothing is open"
#[test]
fn the_pane_is_named_view_and_says_nothing_is_open() {
    let mut core = Core::new(&[]);
    let mut screen = window(&mut core);
    screen.harness.get_by_label("View tab").click();
    core.run(&mut screen);
    screen.harness.get_by_label("Nothing is open");
    let shared = screen.shared.lock().unwrap();
    assert!(
        shared
            .features
            .titles()
            .contains(&(FeatureId::Browser, "View"))
    );
}

// Given: a conversation where an agent has a page open
// Then: the pane starts at Agent browser; opening a page in View changes it to Preview, where
//       the page fills what is left of the pane inside the window, and the pane does not scroll
#[cfg(target_os = "linux")]
#[test]
fn a_conversation_with_an_agent_page_starts_at_agent_browser_and_view_fills_the_pane() {
    let mut core = Core::new(&["run-1"]);
    let mut screen = window(&mut core);
    screen.harness.get_by_label("View tab").click();
    core.run(&mut screen);
    assert!(
        screen
            .shared
            .lock()
            .unwrap()
            .features
            .browser_mut()
            .unwrap()
            .shows_agent_browser()
    );
    screen.harness.get_by_label("run-1");
    screen.capture("view-agent-browser");

    screen
        .harness
        .get_by_label("Open Login report in View")
        .click();
    core.run(&mut screen);
    assert!(
        !screen
            .shared
            .lock()
            .unwrap()
            .features
            .browser_mut()
            .unwrap()
            .shows_agent_browser()
    );
    screen.harness.get_by_label("An agent page is open");
    screen.capture("view-preview-dot");
    let tools = screen.harness.get_by_label("Capture").rect();
    let height = screen
        .shared
        .lock()
        .unwrap()
        .features
        .browser_mut()
        .unwrap()
        .wanted_page_height()
        .expect("the page was given a size") as f32;
    let bottom = tools.max.y + height;
    assert!(
        bottom <= SIZE.y,
        "the page ends at {bottom}, in a window {} high",
        SIZE.y
    );
    let centre = tools.center();
    screen.harness.event(egui::Event::PointerMoved(centre));
    screen.harness.run_steps(2);
    screen.harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -120.0),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    });
    core.run(&mut screen);
    let after = screen.harness.get_by_label("Capture").rect();
    assert!(
        (after.min.y - tools.min.y).abs() < 0.5,
        "the pane scrolled: {tools:?} then {after:?}"
    );

    // An image beside the page: its picture is inside the window too.
    screen.harness.get_by_label("Open Shot in View").click();
    core.run_to_the_picture(&mut screen);
    screen.capture("view-tabs");
    let picture = screen
        .harness
        .get_all_by_role(Role::Image)
        .find(|node| node.accesskit_node().label().as_deref() == Some("Shot"))
        .expect("the picture of the image")
        .rect();
    assert!(
        picture.max.y <= SIZE.y && picture.max.x <= SIZE.x,
        "{picture:?}"
    );
}

// Given: a conversation with no agent page
// Then: the pane opens at Preview with its words centered in the pane
#[test]
fn a_conversation_without_an_agent_page_starts_at_preview() {
    let mut core = Core::new(&[]);
    let mut screen = window(&mut core);
    screen.harness.get_by_label("View tab").click();
    core.run(&mut screen);
    assert!(
        !screen
            .shared
            .lock()
            .unwrap()
            .features
            .browser_mut()
            .unwrap()
            .shows_agent_browser()
    );
    screen.harness.get_by_label("Nothing is open");
    screen.capture("view-empty");
    screen.harness.get_by_label("Show Agent browser").click();
    core.run(&mut screen);
    screen.harness.get_by_label("No agent page is open");
    screen.capture("view-agent-empty");
}
