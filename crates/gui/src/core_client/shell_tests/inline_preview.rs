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

fn report_row(run: &str, index: u64, artifact: u8, title: &str) -> CommittedMessage {
    view(json!({
        "thread": "thr-1", "run": run, "index": index.to_string(), "role": "artifacts",
        "content": {"type": "inline", "payload": {"text": ""}},
        "presentation": {"title": "Report", "artifacts": [{
            "artifact_id": format!("artifact-{}", format!("{artifact:02x}").repeat(16)),
            "digest": format!("{artifact:02x}").repeat(32), "title": title,
            "media_type": "text/html",
        }]},
    }))
}

fn step(index: u64) -> CommittedMessage {
    view(json!({
        "thread": "thr-1", "run": "run-1a", "index": index.to_string(), "role": "user",
        "content": {"type": "inline", "payload": {"text": format!("Step {index}")}},
    }))
}

/// thr-1 with a long conversation ending in a page card, and its running subagent run-1a, whose
/// stacked transcript in the Agents tab is long too and ends in a card of its own. The window is
/// drawn with a renderer, the subagent's history read.
fn with_subagent_cards() -> Screen {
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let mut screen = screen_from(SIZE, local, |shared| {
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        let mut history: Vec<CommittedMessage> = (0..40)
            .map(|index| message(index, "user", &format!("Question {index}")))
            .collect();
        history.push(report_row("run-1", 40, 1, "Login report"));
        history.push(super::run_tabs::child_message());
        shared
            .cache
            .runs
            .insert("run-1a".into(), super::run_tabs::subagent("running"));
        shared.cache.history.insert("thr-1".into(), history);
    });
    screen.settle_runs();
    let page = Page {
        items: subagent_rows(false),
        next_cursor: None,
        snapshot_revision: Revision(1),
    };
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .run_history_page("run-1a", page, false);
    screen.browser_online(true);
    screen.harness.run_steps(4);
    screen
}

/// The subagent's first page: its steps and then its card, with one more step after the card when
/// `later`.
fn subagent_rows(later: bool) -> Vec<CommittedMessage> {
    let mut items: Vec<CommittedMessage> = (1..=30).map(step).collect();
    items.push(report_row("run-1a", 31, 2, "Subagent report"));
    if later {
        items.push(step(32));
    }
    items
}

fn y_of(screen: &Screen, label: &str) -> f32 {
    screen.harness.get_by_label(label).rect().min.y
}

// Given: the Conversation with the live page, which has the keyboard, and the Agents tab with
//        the subagent's transcript, both long and both following their end
// When: a message arrives in each
// Then: the Agents tab follows its end (what was last moves up), the Conversation stays where it
//       is (the page keeps the place the person looks at)
#[test]
fn only_the_conversation_with_the_page_stops_following_beside_the_agents_tab() {
    let mut screen = with_subagent_cards();
    let mut renderer = Renderer::default();
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    screen.run_preview(&mut renderer);
    assert_eq!(live_stage(&screen).as_deref(), Some("live"));
    screen
        .harness
        .get_by_label("Live preview of Login report")
        .click();
    screen.harness.run_steps(3);
    screen
        .harness
        .event(egui::Event::PointerMoved(egui::pos2(1.0, 899.0)));
    screen.harness.run_steps(3);
    let conversation = y_of(&screen, "Live preview of Login report");
    let agents = y_of(&screen, "Preview of Subagent report");

    {
        let mut shared = screen.shared.lock().unwrap();
        shared
            .cache
            .history
            .get_mut("thr-1")
            .unwrap()
            .push(message(41, "user", "Question 41"));
        let page = Page {
            items: subagent_rows(true),
            next_cursor: None,
            snapshot_revision: Revision(2),
        };
        shared.cache.run_history_page("run-1a", page, false);
    }
    screen.harness.run_steps(6);
    assert!(
        (y_of(&screen, "Live preview of Login report") - conversation).abs() < 1.0,
        "the Conversation followed its end while the page had the keyboard"
    );
    assert!(
        (y_of(&screen, "Preview of Subagent report") - agents).abs() > 1.0,
        "the Agents tab stopped following its end"
    );
}

// Given: the live page of the Conversation, and a card of the subagent in the Agents tab
// Then: that card is a still picture and no live page is offered there; pressing it opens its
//       artifact in the Browser pane and the page in the Conversation ends
#[test]
fn a_card_of_the_agents_tab_stays_a_picture_and_opens_the_pane_ending_the_live_page() {
    let mut screen = with_subagent_cards();
    let mut renderer = Renderer::default();
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    screen.run_preview(&mut renderer);
    assert_eq!(live_stage(&screen).as_deref(), Some("live"));
    assert!(
        screen
            .harness
            .query_by_label("Live preview of Subagent report")
            .is_none()
    );

    screen
        .harness
        .get_by_label("Preview of Subagent report")
        .click();
    screen.run_preview(&mut renderer);
    assert!(live_stage(&screen).is_none(), "the live page went on");
    screen.harness.get_by_label("Preview of Subagent report");
    screen.harness.get_by_label("Capture");
    let id = format!("artifact-{}", "02".repeat(16));
    screen.harness.get_by_label(&format!("Close {id}"));
}

// Given: the Browser tab beside the Conversation (both in view), and the page of a card live
// When: the renderer sends one more frame
// Then: the page's frame is taken in exactly once (shown frames advance by one), and the Browser
//       pane lists no tab for the page
#[test]
fn a_frame_of_the_live_page_is_taken_in_once_while_the_browser_tab_is_in_view() {
    let mut screen = report_card(true);
    {
        let dock = &mut screen.harness.state_mut().dock;
        let tab = CoreTab::Feature(FeatureId::Browser);
        let path = dock.find_tab(&tab).expect("the Browser tab");
        dock.remove_tab(path);
        shell::focus_beside(dock, tab, CoreTab::Feature(FeatureId::Execution));
    }
    screen.harness.run_steps(3);
    let mut renderer = Renderer::default();
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    screen.run_preview(&mut renderer);
    assert_eq!(live_stage(&screen).as_deref(), Some("live"));
    assert!(
        screen
            .harness
            .query_by_label_contains("Close artifact-")
            .is_none(),
        "the pane lists a tab for the live page"
    );

    let before = frames_shown(&screen);
    renderer.publish_frames(&mut screen.shared.lock().unwrap());
    screen.harness.run_steps(4);
    assert_eq!(frames_shown(&screen), before + 1);
}

fn modal_rect(screen: &Screen) -> egui::Rect {
    screen
        .harness
        .get_by_label("Live preview of Login report")
        .rect()
}

fn pressed_inputs(renderer: &Renderer) -> usize {
    renderer
        .inputs
        .iter()
        .filter(|(method, params)| {
            method == "Input.dispatchMouseEvent" && params["type"] == "mousePressed"
        })
        .count()
}

fn enlarged_card(renderer: &mut Renderer) -> Screen {
    let mut screen = report_card(true);
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    screen.run_preview(renderer);
    screen.harness.get_by_label("Expand Login report").click();
    screen.run_preview(renderer);
    screen.harness.run_steps(4);
    screen.run_preview(renderer);
    screen
}

// Given: the page of a card running in place
// When: the card is expanded, and then the modal is closed
// Then: the same page is shown in a standard modal at the modal's size (the renderer has one
//       page throughout, and the Browser pane none), and it runs on in its card afterwards
#[cfg(target_os = "linux")]
#[test]
fn expanding_the_live_page_moves_it_into_a_modal_and_closing_gives_it_back() {
    let mut screen = report_card(true);
    let mut renderer = Renderer::default();
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    screen.run_preview(&mut renderer);
    assert_eq!(live_stage(&screen).as_deref(), Some("live"));
    assert_eq!(renderer.viewports.len(), 1);

    screen.harness.get_by_label("Expand Login report").click();
    screen.run_preview(&mut renderer);
    screen.harness.run_steps(4);
    screen.run_preview(&mut renderer);
    assert_eq!(live_stage(&screen).as_deref(), Some("live"));
    assert_eq!(renderer.viewports.len(), 1, "the same page, no second one");
    let content = screen.harness.ctx.content_rect();
    crate::theme::widgets::assert_standard_modal(screen.harness.output(), content);
    renderer.publish_frames(&mut screen.shared.lock().unwrap());
    screen.harness.run_steps(4);
    screen.capture("card-enlarged");
    let page = modal_rect(&screen);
    let viewport = renderer.viewports.values().next().unwrap();
    assert_eq!(
        (viewport.width, viewport.height),
        (page.width().round() as u32, page.height().round() as u32),
        "the page is laid out at the modal's size"
    );
    assert!(
        screen.harness.query_by_label("Capture").is_none(),
        "the Browser pane stayed behind"
    );

    screen.harness.get_by_label("Close enlarged view").click();
    screen.harness.run_steps(4);
    screen.run_preview(&mut renderer);
    assert!(
        screen
            .harness
            .query_by_label("Close enlarged view")
            .is_none()
    );
    assert_eq!(live_stage(&screen).as_deref(), Some("live"));
    assert_eq!(renderer.viewports.len(), 1);
    screen.harness.get_by_label("Live preview of Login report");
    screen.capture("card-shrunk");
}

// Given: a card that is a still picture
// When: it is expanded
// Then: its page opens at the modal's size, and no pane tab is made for it
#[cfg(target_os = "linux")]
#[test]
fn expanding_a_still_card_opens_its_page_at_the_modals_size() {
    let mut screen = report_card(true);
    let mut renderer = Renderer::default();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Expand Login report").click();
    screen.run_preview(&mut renderer);
    screen.harness.run_steps(4);
    screen.run_preview(&mut renderer);
    assert_eq!(live_stage(&screen).as_deref(), Some("live"));
    assert_eq!(renderer.viewports.len(), 1);
    let page = modal_rect(&screen);
    let viewport = renderer.viewports.values().next().unwrap();
    assert_eq!(
        (viewport.width, viewport.height),
        (page.width().round() as u32, page.height().round() as u32)
    );
    assert!(screen.harness.query_by_label("Capture").is_none());
}

// Given: a card page as a still picture, and a window with no renderer
// Then: the card offers no Expand from its very first drawing, and a press opens the pane
#[test]
fn without_a_renderer_a_card_does_not_offer_to_expand() {
    let mut screen = report_card(false);
    assert!(
        screen
            .harness
            .query_by_label("Expand Login report")
            .is_none(),
        "not even before the picture's state is known"
    );
    screen.harness.run_steps(3);
    assert!(
        screen
            .harness
            .query_by_label("Expand Login report")
            .is_none()
    );
    let mut renderer = Renderer::default();
    screen.run_preview(&mut renderer);
    screen
        .harness
        .get_by_label("Preview of Login report")
        .click();
    screen.run_preview(&mut renderer);
    assert!(live_stage(&screen).is_none());
}

// Given: an enlarged page
// When: the question about closing the window appears in the very frame the page is pressed and
//       Escape is pressed
// Then: neither reaches the page nor closes the modal (it takes the input a frame later, when
//       the question is already on top); the same press without the question does reach the page
#[cfg(target_os = "linux")]
#[test]
fn the_question_about_closing_the_window_takes_the_press_and_escape_it_appears_with() {
    let escape = egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: Some(egui::Key::Escape),
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    for question in [false, true] {
        let mut renderer = Renderer::default();
        let mut screen = enlarged_card(&mut renderer);
        let at = modal_rect(&screen).center();
        screen.harness.hover_at(at);
        screen.harness.run_steps(2);
        screen.run_preview(&mut renderer);
        let before = pressed_inputs(&renderer);

        let input = screen.harness.input_mut();
        input.events.push(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        input.events.push(escape.clone());
        if question {
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .events
                .push(egui::ViewportEvent::Close);
        }
        screen.harness.step();
        screen.harness.run_steps(3);
        screen.run_preview(&mut renderer);
        let reached = pressed_inputs(&renderer) - before;
        assert_eq!(reached, usize::from(!question), "question={question}");
        assert_eq!(
            screen
                .harness
                .query_by_label("Close enlarged view")
                .is_some(),
            question,
            "question={question}: the modal is closed by Escape only without the question"
        );
    }
}

// Given: the composer holding the keyboard with a draft
// When: a card is expanded and keys are typed (the page has not been pressed)
// Then: the draft does not change: the keys do not go to the conversation behind the modal
#[cfg(target_os = "linux")]
#[test]
fn keys_typed_while_a_page_is_enlarged_do_not_reach_the_composer() {
    let mut renderer = Renderer::default();
    let mut screen = report_card(true);
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Message").type_text("a");
    screen.harness.run_steps(2);
    assert_eq!(screen.draft("thr-1"), "a");

    screen.harness.get_by_label("Expand Login report").click();
    screen.run_preview(&mut renderer);
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Close enlarged view");
    screen.harness.event(egui::Event::Text("z".into()));
    screen.harness.run_steps(3);
    assert_eq!(screen.draft("thr-1"), "a");
}
