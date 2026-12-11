//! The live page of the conversation as the whole window drives it: a page card pressed becomes
//! the page in place (the Browser tab stays behind), and an Open anywhere ends it.
use super::english_panes::Renderer;
use super::*;

const SIZE: egui::Vec2 = egui::vec2(1440.0, 900.0);

/// thr-1 whose newest message presents the report page, with a renderer the test plays.
fn report_card(renderer: bool) -> Screen {
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let row: CommittedMessage = view(json!({
        "thread": "thr-1", "run": "run-1", "index": "9", "role": "artifacts",
        "content": {"type": "inline", "payload": {"text": ""}},
        "presentation": {"title": "Report", "artifacts": [{
            "artifact_id": format!("artifact-{}", "01".repeat(16)),
            "digest": "01".repeat(32), "title": "Login report", "media_type": "text/html",
        }]},
    }));
    let mut screen = screen_from(SIZE, local, |shared| {
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        shared.cache.history.insert("thr-1".into(), vec![row]);
    });
    screen.settle();
    screen.browser_online(renderer);
    screen
}

fn live_stage(screen: &Screen) -> Option<String> {
    let mut shared = screen.shared.lock().unwrap();
    shared.features.browser_mut().and_then(|browser| {
        browser.inline_view().map(|view| match view.stage {
            crate::core_client::inline_live::Stage::Live => "live".to_owned(),
            crate::core_client::inline_live::Stage::Loading => "loading".to_owned(),
            other => format!("{other:?}"),
        })
    })
}

fn frames_shown(screen: &Screen) -> u64 {
    let mut shared = screen.shared.lock().unwrap();
    shared
        .features
        .browser_mut()
        .map_or(0, |b| b.frames_shown())
}

// Given: a conversation whose card presents a page, and a renderer
// When: the still picture is pressed
// Then: the card is the page in place, its frames arrive while the Browser tab stays behind (no
//       pane tab, no Browser toolbar), and "Stop live page" gives the still picture back
#[test]
fn a_pressed_card_runs_the_page_in_place_and_stop_gives_the_picture_back() {
    let mut screen = report_card(true);
    let mut renderer = Renderer::default();
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    screen.run_preview(&mut renderer);
    screen.harness.get_by_label("Live preview of Login report");
    assert_eq!(live_stage(&screen).as_deref(), Some("live"));
    assert!(frames_shown(&screen) >= 1, "the page's frame is on screen");
    assert!(
        screen.harness.query_by_label("Capture").is_none()
            && screen
                .harness
                .query_by_label_contains("A preview appears here")
                .is_none(),
        "the Browser tab stayed behind"
    );

    screen.harness.get_by_label("Stop live page").click();
    screen.run_preview(&mut renderer);
    screen.harness.get_by_label("Preview of Login report");
    assert!(live_stage(&screen).is_none());
}

// Given: the page running in place
// When: the card's Open is pressed
// Then: the page ends in the card and opens in the Browser pane, which comes to the front
#[test]
fn open_ends_the_live_page_and_opens_the_pane() {
    let mut screen = report_card(true);
    let mut renderer = Renderer::default();
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    screen.run_preview(&mut renderer);
    assert_eq!(live_stage(&screen).as_deref(), Some("live"));

    screen.harness.get_by_label("Open Login report").click();
    screen.run_preview(&mut renderer);
    assert!(live_stage(&screen).is_none());
    screen.harness.get_by_label("Capture");
}

// Given: a conversation with no renderer in the window
// When: the still picture is pressed
// Then: the Browser pane opens the page and says why it cannot run it, as it did before
#[test]
fn without_a_renderer_a_press_opens_the_pane_which_says_why() {
    let mut screen = report_card(false);
    let mut renderer = Renderer::default();
    screen.run_preview(&mut renderer);
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    screen.run_preview(&mut renderer);
    assert!(live_stage(&screen).is_none());
    screen
        .harness
        .get_by_label_contains("Offline preview unavailable: this window has no renderer");
}
