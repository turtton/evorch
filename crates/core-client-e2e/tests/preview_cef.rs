//! The core-client page against a production core with the real renderer helper (real CEF):
//! a conversation reaches an artifact's body, its preview and the preview's inspection by
//! clicks. The preview runs in the helper the window itself starts (the GUI-owned path), so
//! the core's own renderer is neither used nor held up by it: the core stays without a
//! helper, a core whose renderer is full does not stop a preview, and an agent's
//! `inspect_artifact` page works with no GUI at all. Every wait observes an explicit change of
//! the shared client or of the core. The tests are `#[ignore]`d: the `cef-e2e` job supplies
//! `EVORCH_RENDERER_EXE` and the sealed guard bundle (`EVORCH_PROCESS_GUARD_BUNDLE`).
#![cfg(target_os = "linux")]
use egui_kittest::kittest::Queryable;
use runtime::artifacts::ArtifactPages as _;
use workbench_protocol::{
    namespaces::browser::{BrowserQuery, BrowserReply, RendererPhase, RendererStatus},
    queries::{Query, QueryReply},
};

#[allow(dead_code)]
#[path = "../../evorch-core/tests/renderer_support/data_peer.rs"]
mod data_peer;
#[path = "cef_support/mod.rs"]
mod support;
use support::{Window, open_window};

type NoRenderer = egui_kittest::LazyRenderer;

/// Activates the widget by keyboard (focus it, then Enter), not by a pointer at the place where
/// it was last drawn. The page is still laying out while the core's answers arrive, so a widget
/// can move between the frame the test saw it in and the frame that handles the pointer; egui
/// then does not count the click, and the test would wait for a result that nobody asked for.
/// A focused widget is found by its accessibility id, wherever it has moved to.
fn press_enter_on_focus(window: &mut Window) {
    window.harness.run_steps(1);
    window.harness.key_press(egui::Key::Enter);
    window.harness.run_steps(8);
}

fn click(window: &mut Window, label: &str) {
    window
        .harness
        .get_all_by_label_contains(label)
        .next()
        .unwrap_or_else(|| panic!("{label:?} is not on the page"))
        .focus();
    press_enter_on_focus(window);
}

fn click_exact(window: &mut Window, label: &str) {
    window.harness.get_by_label(label).focus();
    press_enter_on_focus(window);
}

fn shows_exact(window: &Window, label: &str) -> bool {
    window.harness.query_by_label(label).is_some()
}

fn shows(window: &Window, label: &str) -> bool {
    window.harness.query_by_label_contains(label).is_some()
}

async fn core_renderer(peer: &data_peer::Peer) -> RendererStatus {
    match peer
        .client
        .query(Query::Browser(BrowserQuery::GetRendererStatus {}))
        .await
        .unwrap()
    {
        QueryReply::Browser(BrowserReply::Status(status)) => status,
        other => panic!("unexpected reply: {other:?}"),
    }
}

/// Opens the artifact from the conversation by clicks and waits until its picture is on screen.
async fn open_from_the_conversation(window: &mut Window) {
    // From the conversation: its "Artifacts" header button brings the artifacts tab
    // forward, where the thread's artifact is listed.
    window.until(|w| shows_exact(w, "Artifacts")).await;
    click_exact(window, "Artifacts");
    window.until(|w| shows(w, "page.html  (")).await;
    click(window, "page.html  (");
    // The choice is taken within the frame of the click: the artifact is opened under its
    // title (an exact label; the row's label is longer). A click that did not land fails here
    // by itself, not as a wait for a body that was never asked for.
    assert!(
        shows_exact(window, "page.html"),
        "the click on the artifact row was not taken"
    );
    window.until(|w| shows_exact(w, "Open preview")).await;
    window.until(|w| shows(w, "<canvas")).await;
    click_exact(window, "Open preview");
    window
        .until(|w| {
            // The local renderer ending the tab, or the page being unavailable, is said in
            // words; report it rather than wait for a picture that cannot come.
            for label in [
                "Offline preview unavailable",
                "The renderer",
                "Could not read",
            ] {
                let failure = w.harness.query_by_label_contains(label);
                assert!(failure.is_none(), "preview failed: {failure:?}");
            }
            w.pictures_shown() > 0
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_conversation_reaches_the_artifact_its_preview_and_its_inspection_after_resync() {
    support::use_real_helper();
    let env = support::start(&[(
        "page.html",
        support::STAMP_PAGE.as_bytes().to_vec(),
        "text/html",
    )])
    .await;
    // A projection resync advances the epoch advertised by hello, while the
    // already-installed renderer keeps its tab/frame epoch. No core restart.
    let projection = env.boot.host.lock().unwrap().projection().clone();
    let renderer_epoch = projection.instance_epoch();
    projection.invalidate();
    assert_ne!(projection.instance_epoch(), renderer_epoch);
    let mut window = open_window(&env, egui::vec2(1100.0, 1500.0), None::<NoRenderer>);
    let watcher = data_peer::Peer::connect(&env.socket, "watcher").await;

    open_from_the_conversation(&mut window).await;
    window.until(|w| !shows(w, "No preview is open")).await;

    // Its inspection result, notices and capture, from the page that runs in the window's
    // own helper.
    click_exact(&mut window, "Inspect");
    click_exact(&mut window, "DOM");
    window.until(|w| shows(w, "Inspection: DOM")).await;
    click_exact(&mut window, "Notices");
    window.until(|w| shows(w, "Page notices")).await;

    // None of it went through the core's renderer: it never started, holds no tab, and no run
    // owns one either.
    let status = core_renderer(&watcher).await;
    assert_eq!(status.phase, RendererPhase::Stopped, "{status:?}");
    assert_eq!(status.tabs_used, 0);
    assert_eq!(
        env.run_tabs(),
        0,
        "the preview is the window's, not a run's"
    );
}

// Given: the core's renderer holds as many tabs as it may (every slot of the budget the agents
//        and other clients share)
// When: a window opens a preview
// Then: it shows the page all the same, and the core's tabs are neither added to nor closed
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_full_core_renderer_does_not_stop_a_window_from_opening_a_preview() {
    support::use_real_helper();
    let env = support::start(&[(
        "page.html",
        support::STAMP_PAGE.as_bytes().to_vec(),
        "text/html",
    )])
    .await;
    let mut peer = data_peer::Peer::connect(&env.socket, "other-client").await;
    let session = peer.session().await;
    let limit = core_renderer(&peer).await.tabs_limit;
    for _ in 0..limit {
        peer.open(&env.artifacts[0].0, &session).await;
    }
    let full = core_renderer(&peer).await;
    assert_eq!(full.tabs_used, full.tabs_limit, "{full:?}");

    let mut window = open_window(&env, egui::vec2(1100.0, 1500.0), None::<NoRenderer>);
    open_from_the_conversation(&mut window).await;
    assert_eq!(core_renderer(&peer).await.tabs_used, full.tabs_limit);
}

// Given: an agent's page opened for a run through the core's renderer
// When: there is no GUI at all, and later a window opens and closes its own preview
// Then: the agent's page answers (`inspect_artifact` reads its accessibility outline) before,
//       during and after, and the window's preview never touches the run's tab
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn an_agents_inspection_works_without_a_gui_and_beside_one() {
    support::use_real_helper();
    let page = support::STAMP_PAGE.as_bytes().to_vec();
    let env = support::start(&[("page.html", page.clone(), "text/html")]).await;
    let opened = env
        .pages
        .open_artifact(support::RUN, page, &env.artifacts[0].1)
        .await
        .unwrap();
    assert_eq!(env.run_tabs(), 1);
    opened.agent().snapshot().await.expect("no GUI is running");

    let mut window = open_window(&env, egui::vec2(1100.0, 1500.0), None::<NoRenderer>);
    open_from_the_conversation(&mut window).await;
    opened
        .agent()
        .snapshot()
        .await
        .expect("a window's preview leaves the run's page alone");
    assert_eq!(env.run_tabs(), 1, "the run's tab stays the only one");

    // The window going away takes only its own helper: the agent's page still answers.
    window
        .actions
        .send(gui::core_client::connection::Action::Shutdown)
        .await
        .unwrap();
    (&mut window.actor).await.unwrap();
    drop(window);
    opened
        .agent()
        .snapshot()
        .await
        .expect("the run's page outlives the window");
    assert_eq!(env.run_tabs(), 1);
}
