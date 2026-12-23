//! The core-client page against a production core with the real renderer helper (real CEF):
//! a conversation reaches an artifact's body, its preview and the preview's inspection by
//! clicks. The preview runs in the helper the window itself starts (the GUI-owned path), so
//! the core's own renderer is neither used nor held up by it: the core stays without a
//! helper, a core whose renderer is full does not stop a preview, and an agent's
//! `inspect_artifact` page works with no GUI at all.
//!
//! The product launch path is exercised by real GUI processes: a copy of this test executable
//! is bound as the `gui` caller of a guard bundle (`bind_copy`), so `bind_installed("gui")`
//! succeeds in it exactly as in the installed `evorch-gui`, and the copy runs
//! `a_window_process`, one window of the core-client page. The test process holds the core and
//! a tap in front of its socket that records every request the window's connection sends.
//!
//! Every wait observes an explicit change of the shared client, of the core, of a process
//! (its exit, a line it prints) or of the page (an answer of the helper). The tests are
//! `#[ignore]`d: the `cef-e2e` job supplies `EVORCH_RENDERER_EXE` and the sealed guard bundle
//! (`EVORCH_PROCESS_GUARD_BUNDLE`).
#![cfg(target_os = "linux")]
use egui_kittest::kittest::{NodeT as _, Queryable};
use runtime::artifacts::ArtifactPages as _;
use std::{
    io::BufRead as _,
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
};
use workbench_protocol::{
    ids::{ProjectId, ThreadId},
    namespaces::browser::{BrowserQuery, BrowserReply, RendererPhase, RendererStatus},
    queries::{Query, QueryReply},
};

#[allow(dead_code)]
#[path = "../../evorch-core/tests/renderer_support/data_peer.rs"]
mod data_peer;
#[path = "cef_support/mod.rs"]
mod support;
use support::{Connect, Preview, Window, open_window, open_window_with};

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

/// Opens the artifact in View by the card's own button, and waits until its picture is on screen
/// (the card's live page, if it runs, ends first).
async fn open_from_the_card(window: &mut Window) {
    click_exact(window, "Open page.html in View");
    picture_on_screen(window).await;
}

/// Opens the artifact from the conversation by clicks and waits until its picture is on screen.
async fn open_from_the_conversation(window: &mut Window) {
    open_in_the_pane(window).await;
    picture_on_screen(window).await;
}

/// Opens the artifact in the View pane from the conversation by clicks (the Artifacts view's
/// "Open in View"; the card's own button is `open_from_the_card`), and does not wait for what the
/// pane shows.
async fn open_in_the_pane(window: &mut Window) {
    // From the conversation: its "Artifacts" header button brings the artifacts tab
    // forward, where the thread's artifact is listed.
    // The Artifacts tab may already be forward (opening the card brought it); then its list is
    // there and the header button is not offered.
    // The tab's own heading carries the same label once it is forward, so the button is asked
    // for by its role.
    let button = |w: &Window| {
        w.harness
            .query_by_role_and_label(egui::accesskit::Role::Button, "Artifacts")
            .is_some()
    };
    window
        .until(|w| button(w) || shows(w, "page.html  ("))
        .await;
    if !shows(window, "page.html  (") {
        window
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Artifacts")
            .focus();
        press_enter_on_focus(window);
    }
    say("artifacts: the row");
    window.until(|w| shows(w, "page.html  (")).await;
    // The conversation's card carries the same title, so the body is told by one more of them.
    let titles = |w: &Window| w.harness.query_all_by_label("page.html").count();
    let before = titles(window);
    click(window, "page.html  (");
    say("artifacts: the body");
    // The choice is taken within the frame of the click: the artifact is opened under its
    // title (an exact label; the row's label is longer). A click that did not land fails here
    // by itself, not as a wait for a body that was never asked for.
    assert!(
        titles(window) > before,
        "the click on the artifact row was not taken"
    );
    window.until(|w| shows_exact(w, "Open in View")).await;
    window.until(|w| shows(w, "<!doctype html>")).await;
    click_exact(window, "Open in View");
}

/// Waits until the preview's picture is on screen; a preview that failed is reported, not waited for.
async fn picture_on_screen(window: &mut Window) {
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
    window.until(|w| !shows(w, "Nothing is open")).await;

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

// ---- one window of the core-client page, in a process of its own ----------------------------

fn say(line: impl std::fmt::Display) {
    println!("window: {line}");
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

/// Presses the card's still picture so that the page runs in place, checks that its frames arrive
/// with the Browser tab left behind, and gives the picture back with Stop.
async fn run_the_card_in_place(window: &mut Window) {
    window
        .until(|w| shows_exact(w, "Preview of page.html"))
        .await;
    let frames = window.frames_shown();
    click_exact(window, "Preview of page.html");
    window
        .until(|w| shows_exact(w, "Live preview of page.html") && w.frames_shown() > frames)
        .await;
    assert!(
        !shows_exact(window, "Capture"),
        "the Browser tab came forward"
    );
    click_exact(window, "Stop live page");
    window
        .until(|w| shows_exact(w, "Preview of page.html"))
        .await;
}

/// Waits for the page's own answer to what was done to it: the accessibility outline is asked
/// again (each ask is answered by the helper, which is the explicit event waited for) until
/// `done` holds. The page reports in the text of its heading what it has seen.
async fn inspect_until(window: &mut Window, mut done: impl FnMut(&Window) -> bool) {
    loop {
        let before = window.results_taken();
        click_exact(window, "Inspect");
        click_exact(window, "Accessibility");
        window.until(|w| w.results_taken() > before).await;
        if done(window) {
            return;
        }
    }
}

/// The width the page reports for itself (`w=` in the heading it writes).
fn reported_width(window: &Window) -> Option<u32> {
    let label = window
        .harness
        .query_all_by_label_contains("w=")
        .find_map(|node| {
            let node = node.accesskit_node();
            node.label().or_else(|| node.value())
        })?;
    let digits = label.split("w=").nth(1)?;
    digits
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

fn click_page(window: &mut Window) {
    // The page area starts under the preview's tool row; the page's control covers its top left.
    let capture = window.harness.get_by_label("Capture").rect();
    let at = egui::pos2(capture.left() + 100.0, capture.bottom() + 100.0);
    window.harness.event(egui::Event::PointerMoved(at));
    window.harness.run_steps(2);
    for pressed in [true, false] {
        window.harness.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        window.harness.run_steps(2);
    }
}

/// What the page says when its image and background are in and every isolation probe was refused
/// (see `support::interactive_page`): the offline renderer's own isolation, as the product's
/// window (the helper it binds with `bind_installed("gui")`) runs it.
const PAGE_READY: &[&str] = &[
    "img=ok",
    "css=ok",
    "fetchlo=blocked",
    "fetchnet=blocked",
    "fetchfile=blocked",
    "xhr=blocked",
    "ws=blocked",
    "popup=blocked",
    "clip=blocked",
    "netimg=blocked",
    "fileimg=blocked",
    "nav=tried",
    "rtc=removed",
    "origin=https://artifact.evorch.invalid",
];

/// What a user does with an open preview: the page runs (its image, its CSS background, its
/// script, with the network refused), click, type, try to paste (not forwarded), copy selected
/// text to the GUI's clipboard output, resize, and get answers to Notices, Capture and Inspect.
async fn drive(window: &mut Window) {
    say("drive: the page runs");
    inspect_until(window, |w| {
        // A probe that got through is reported at once, not waited out.
        assert!(!shows(w, "LEAK"), "the page got through an isolation probe");
        PAGE_READY.iter().all(|report| shows(w, report))
    })
    .await;
    assert!(
        !shows(window, "LEAK"),
        "the page got through an isolation probe"
    );
    let width = reported_width(window).expect("the page reports its width");
    let clipboard = window.record_clipboard();

    say("drive: click, paste, key, text");
    click_page(window);
    window.harness.event(egui::Event::Paste("pasted".into()));
    window.harness.key_press(egui::Key::K);
    window.harness.event(egui::Event::Text("k".into()));
    window.harness.run_steps(4);
    inspect_until(window, |w| {
        ["click=yes", "key=k", "typed=", "clipwrite=ok"]
            .iter()
            .all(|report| shows(w, report))
    })
    .await;
    // The paste came first and was not forwarded: the only text the page got is the typed one.
    assert!(shows(window, "typed=k"));
    assert!(!shows(window, "pasted"));
    assert!(
        clipboard.lock().unwrap().is_empty(),
        "a page script wrote to the OS clipboard"
    );

    say("drive: copy the selected text");
    click_page(window); // The fixture selects the existing input value on click.
    window.harness.event(egui::Event::Copy);
    window
        .until(|_| !clipboard.lock().unwrap().is_empty())
        .await;
    assert_eq!(clipboard.lock().unwrap().as_slice(), ["k"]);

    say("drive: resize");
    window.harness.set_size(egui::vec2(900.0, 1500.0));
    window.harness.run_steps(4);
    inspect_until(window, |w| {
        reported_width(w).is_some_and(|reported| reported != width)
    })
    .await;

    say("drive: notices");
    let before = window.results_taken();
    click_exact(window, "Notices");
    window.until(|w| w.results_taken() > before).await;
    assert!(shows(window, "Page notices"));
    // The renderer refused the page's navigation to the loopback listener, and said so.
    assert!(
        shows(window, "Blocked: navigation http://127.0.0.1:"),
        "the refused navigation is not among the notices"
    );
    assert!(
        !shows(window, "LEAK"),
        "the page got through an isolation probe"
    );

    say("drive: capture");
    click_exact(window, "Capture");
    window.until(|w| shows(w, "Captured image")).await;
}

async fn close_the_preview(window: &mut Window, title: &str) {
    click(window, &format!("Close {title}"));
    window
        .until(|w| w.pictures_shown() == 0 && shows(w, "Nothing is open"))
        .await;
}

/// The text of the first node whose label contains `part`.
fn label_containing(window: &Window, part: &str) -> String {
    let node = window
        .harness
        .get_all_by_label_contains(part)
        .next()
        .unwrap_or_else(|| panic!("{part:?} is not on the page"));
    let node = node.accesskit_node();
    node.label()
        .or_else(|| node.value())
        .unwrap_or_default()
        .to_string()
}

/// Ends when the process that started this one closes its stdin.
async fn until_stdin_closes() {
    tokio::task::spawn_blocking(|| std::io::copy(&mut std::io::stdin(), &mut std::io::sink()))
        .await
        .unwrap()
        .unwrap();
}

/// One window with the Browser pane the product configures, driven by what the environment
/// names; the tests that start it read its lines. A test that is not started this way does
/// nothing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a process of the tests that start windows: they set EVORCH_E2E_WINDOW_MODE"]
async fn a_window_process() {
    let Ok(mode) = std::env::var("EVORCH_E2E_WINDOW_MODE") else {
        return;
    };
    let connect = Connect {
        identity: core_instance::ConfigIdentity::new(Path::new(&var("EVORCH_E2E_IDENTITY_DIR")))
            .unwrap(),
        socket: var("EVORCH_E2E_SOCKET").into(),
        project: ProjectId::new(support::PROJECT).unwrap(),
        thread: ThreadId::new(support::THREAD).unwrap(),
    };
    let config = PathBuf::from(var("EVORCH_E2E_CONFIG"));
    // With no preview configured every card is Unavailable at once (nothing is started).
    let preview = if std::env::var_os("EVORCH_E2E_NO_PREVIEW").is_some() {
        Preview::None
    } else {
        Preview::Product(config)
    };
    let mut window = open_window_with(
        connect,
        egui::vec2(1100.0, 1500.0),
        None::<NoRenderer>,
        preview,
    );
    match mode.as_str() {
        // Both entries, one after the other: the card's page run in place (the pane stays behind),
        // then the card's Open in View, whose pane has everything a user does.
        "entries" => {
            run_the_card_in_place(&mut window).await;
            say("card done");
            window.harness.set_size(egui::vec2(1100.0, 1500.0));
            window.harness.run_steps(4);
            open_from_the_card(&mut window).await;
            drive(&mut window).await;
            close_the_preview(&mut window, "artifact-").await;
            say("view done");
        }
        // A preview that runs until its stdin closes, and does what the test tells it on stdin:
        // `resize W` resizes the window and says (`resized`) when the page has reported another
        // width and the helper has delivered a frame after it.
        "hold" => {
            open_in_the_pane(&mut window).await;
            picture_on_screen(&mut window).await;
            inspect_until(&mut window, |w| reported_width(w).is_some()).await;
            // Keep a marker in the live document so reloading it cannot pass the resize check.
            click_page(&mut window);
            inspect_until(&mut window, |w| shows(w, "click=yes")).await;
            say(format!(
                "opened {}",
                reported_width(&window).expect("the page reports its width")
            ));
            let (commands, mut lines) = tokio::sync::mpsc::unbounded_channel();
            std::thread::spawn(move || {
                for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                    if commands.send(line).is_err() {
                        break;
                    }
                }
            });
            loop {
                let line = tokio::select! {
                    line = lines.recv() => line,
                    () = window.until(|_| false) => None,
                };
                let Some(line) = line else { break };
                let width: f32 = line
                    .strip_prefix("resize ")
                    .and_then(|width| width.parse().ok())
                    .unwrap_or_else(|| panic!("unknown command {line:?}"));
                let before = reported_width(&window).expect("the page reports its width");
                let frames = window.frames_shown();
                window.harness.set_size(egui::vec2(width, 1500.0));
                window.harness.run_steps(4);
                inspect_until(&mut window, |w| {
                    reported_width(w).is_some_and(|reported| reported != before)
                })
                .await;
                assert!(shows(&window, "click=yes"), "the preview reloaded");
                window.until(|w| w.frames_shown() > frames).await;
                say(format!(
                    "resized {}",
                    reported_width(&window).expect("the page reports its width")
                ));
            }
        }
        // The card gets its picture with no Open; a later Open in View of the Artifacts view runs the page
        // in the pane.
        // A card that is given up never gets a picture: that is said, not waited out.
        "card" => {
            let _ = tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .with_env_filter("gui::core_client::features::browser::snapshot=debug")
                .try_init();
            let artifact = serde_json::from_str(&var("EVORCH_E2E_CARD_ARTIFACT")).unwrap();
            match window.card_picture(&artifact).await {
                Err(reason) => say(format!("card gone {reason}")),
                Ok(()) => {
                    say("card picture");
                    assert_eq!(window.pictures_shown(), 0, "no pane preview was made");
                    window.harness.run_steps(16);
                    assert_eq!(window.card_pictures(), 1);
                    say("rendered again");
                    open_in_the_pane(&mut window).await;
                    picture_on_screen(&mut window).await;
                    inspect_until(&mut window, |w| reported_width(w).is_some()).await;
                    say("pane works");
                    assert_eq!(window.card_pictures(), 1);
                }
            }
        }
        // Pressing the card's picture runs the page in place (the window's own helper delivers its
        // frames to the card, with the Browser tab left behind), and Stop gives the picture back.
        "live" => {
            let artifact = serde_json::from_str(&var("EVORCH_E2E_CARD_ARTIFACT")).unwrap();
            match window.card_picture(&artifact).await {
                Err(reason) => say(format!("card gone {reason}")),
                Ok(()) => {
                    say("card picture");
                    let frames = window.frames_shown();
                    click_exact(&mut window, "Preview of page.html");
                    window
                        .until(|w| {
                            shows_exact(w, "Live preview of page.html") && w.frames_shown() > frames
                        })
                        .await;
                    assert!(
                        !shows_exact(&window, "Capture"),
                        "the Browser tab came forward"
                    );
                    say("live running");
                    click_exact(&mut window, "Stop live page");
                    window
                        .until(|w| shows_exact(w, "Preview of page.html"))
                        .await;
                    say("live stopped");
                }
            }
        }
        // A window whose renderer cannot be had: the pane says why and shows the page's source.
        "fallback" => {
            // An Open can supersede the card's automatic snapshot, which may then
            // start its own guard just as the pane reports failure. Wait for the
            // card's final verdict first, so the process check observes the pane.
            let artifact = serde_json::from_str(&var("EVORCH_E2E_CARD_ARTIFACT")).unwrap();
            window
                .card_picture(&artifact)
                .await
                .expect_err("no renderer");
            open_in_the_pane(&mut window).await;
            // The pane's own words come with its source. The Artifacts view shows the same source
            // beside it, so what is asked of the source is whether any of them shows it.
            window
                .until(|w| shows(w, "Offline preview unavailable"))
                .await;
            let any = |part: &str| window.harness.query_all_by_label_contains(part).count() > 0;
            assert_eq!(window.pictures_shown(), 0);
            let reason = label_containing(&window, "Offline preview unavailable");
            say(format!("reason {reason}"));
            say(format!("cut {}", any("Showing the first 256 KiB")));
            // The head of the page's source is on screen, and what follows its first 256 KiB is not.
            say(format!("mark {}", any(support::SOURCE_MARK)));
            say(format!("tail {}", any("id=\"go\"")));
            say("fallback");
            until_stdin_closes().await;
        }
        other => panic!("unknown mode {other}"),
    }
    let ending = window
        .shared
        .lock()
        .unwrap()
        .features
        .browser_mut()
        .and_then(|browser| browser.shutdown_preview());
    if let Some(ending) = ending {
        tokio::task::spawn_blocking(move || ending.join())
            .await
            .unwrap()
            .unwrap();
    }
    window
        .actions
        .send(gui::core_client::connection::Action::Shutdown)
        .await
        .unwrap();
    (&mut window.actor).await.unwrap();
    say("done");
}

// ---- the test side of those processes --------------------------------------------------------

struct GuiProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: tokio::sync::mpsc::UnboundedReceiver<String>,
}

impl GuiProcess {
    /// Starts a window process from `copy` (a bound or an unbound copy of this executable).
    fn start(
        env: &support::Env,
        tap: &support::WireTap,
        copy: &Path,
        mode: &str,
        config: &Path,
        more: &[(&str, &str)],
    ) -> Self {
        let mut command = Command::new(copy);
        command
            .args(["--ignored", "--nocapture", "--exact", "a_window_process"])
            .env("EVORCH_E2E_WINDOW_MODE", mode)
            .env("EVORCH_E2E_IDENTITY_DIR", env.identity_dir())
            .env("EVORCH_E2E_SOCKET", &tap.socket)
            .env("EVORCH_E2E_CONFIG", config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        for (name, value) in more {
            command.env(name, value);
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = tokio::sync::mpsc::unbounded_channel();
        // The lines of a pipe have no async reader here; this thread ends with the pipe.
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                eprintln!("{line}");
                if let Some(line) = line.strip_prefix("window: ")
                    && sender.send(line.to_owned()).is_err()
                {
                    break;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            lines,
        }
    }

    /// The next line the window prints; the window ending first is a failure.
    async fn line(&mut self) -> String {
        self.lines
            .recv()
            .await
            .unwrap_or_else(|| panic!("the window process ended: {:?}", self.child.try_wait()))
    }

    async fn until_line(&mut self, expected: &str) {
        self.lines_until(expected).await;
    }

    /// The lines up to the one that is `expected` (which is the last of them).
    async fn lines_until(&mut self, expected: &str) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            let line = self.line().await;
            lines.push(line.clone());
            if line == expected {
                return lines;
            }
        }
    }

    /// Waits for the card window to say its picture was made; the reason it says when the card
    /// was given up instead is the error.
    async fn card_picture(&mut self) -> Result<(), String> {
        loop {
            let line = self.line().await;
            if line == "card picture" {
                return Ok(());
            }
            if let Some(reason) = line.strip_prefix("card gone ") {
                return Err(reason.to_owned());
            }
        }
    }

    /// What follows `prefix` in the next line that starts with it.
    async fn line_after(&mut self, prefix: &str) -> String {
        loop {
            if let Some(rest) = self.line().await.strip_prefix(prefix) {
                return rest.to_owned();
            }
        }
    }

    /// Tells the window a command (a line on its stdin).
    fn tell(&mut self, command: &str) {
        use std::io::Write as _;
        let stdin = self
            .stdin
            .as_mut()
            .expect("the window still reads its stdin");
        writeln!(stdin, "{command}").unwrap();
        stdin.flush().unwrap();
    }

    /// Tells the window to end (it ends when its stdin closes) and waits for its exit.
    async fn finish(mut self) {
        drop(self.stdin.take());
        let status = tokio::task::spawn_blocking(move || self.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success(), "the window process failed: {status:?}");
    }

    /// The processes below this one, as they are now.
    fn descendants(&self) -> Vec<i32> {
        let mut found = Vec::new();
        walk_descendants(self.child.id() as i32, |pid| {
            found.push(pid);
            true
        });
        found
    }
}

/// `visit` returns false to stop at a process without visiting its children.
fn walk_descendants(pid: i32, mut visit: impl FnMut(i32) -> bool) {
    let mut pending = vec![pid];
    while let Some(pid) = pending.pop() {
        for task in std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let children =
                std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
            for child in children
                .split_whitespace()
                .filter_map(|value| value.parse::<i32>().ok())
            {
                if visit(child) {
                    pending.push(child);
                }
            }
        }
    }
}

/// A handle on the process, or none when it has already ended.
fn pidfd(pid: i32) -> Option<OwnedFd> {
    // SAFETY: pidfd_open returns a new descriptor that nothing else owns.
    unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32;
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            assert_eq!(
                error.raw_os_error(),
                Some(libc::ESRCH),
                "pidfd_open({pid}): {error}"
            );
            return None;
        }
        Some(OwnedFd::from_raw_fd(fd))
    }
}

enum Observe {
    WholeTree,
    ThroughRenderer,
}

/// The target must lose its entire tree. For the bystander, the guard and the same renderer
/// instance must stay alive. Descendants of the renderer have a different lifecycle: Chromium
/// can exit them independently, and `/proc` can still list their zombies before the kill.
fn observe(window: &GuiProcess, scope: Observe) -> Vec<(i32, OwnedFd)> {
    let executable = std::env::var_os("EVORCH_RENDERER_EXE").unwrap();
    let mut handles = Vec::new();
    let mut renderer = false;
    walk_descendants(window.child.id() as i32, |pid| {
        let is_renderer = std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmdline| {
            cmdline.split(|byte| *byte == 0).next() == Some(executable.as_encoded_bytes())
        });
        match pidfd(pid) {
            Some(fd) => {
                if is_renderer {
                    assert!(!has_exited(&fd), "the window's renderer {pid} ended");
                    renderer = true;
                }
                handles.push((pid, fd));
            }
            None => assert!(!is_renderer, "the window's renderer {pid} ended"),
        }
        !is_renderer || matches!(scope, Observe::WholeTree)
    });
    assert!(
        renderer,
        "the window's renderer is among the processes observed"
    );
    handles
}

/// Whether the process has ended, without waiting.
fn has_exited(fd: &OwnedFd) -> bool {
    poll(fd, 0)
}

/// Waits until the process ends (a pidfd becomes readable when it does).
async fn exits(fd: OwnedFd) {
    tokio::task::spawn_blocking(move || {
        assert!(poll(&fd, -1));
    })
    .await
    .unwrap();
}

fn poll(fd: &OwnedFd, timeout: i32) -> bool {
    let mut fds = [libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    loop {
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, timeout) };
        if ready >= 0 {
            return ready == 1;
        }
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::Interrupted
        );
    }
}

/// Counts the connections that reach the host from the page: a loopback listener.
fn loopback_listener() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (port, hits)
}

// Given: what the tap recognizes as a request for the core's renderer
// Then: it is every request type of the core's renderer and of the old desktop preview
//       (`open_preview`), as the real protocol types serialize them, and nothing the window
//       legitimately asks (reading an artifact, listing them)
#[test]
fn the_tap_recognizes_every_request_for_the_cores_renderer_and_the_old_preview() {
    use workbench_protocol::{
        commands::Command,
        namespaces::{
            artifacts::{ArtifactRef, ArtifactsCommand},
            browser::{BrowserCommand, RendererId, RendererSessionRef, RendererViewport},
        },
    };
    let id = || RendererId::new("a".repeat(32)).unwrap();
    let artifact = ArtifactRef {
        project: ProjectId::new(support::PROJECT).unwrap(),
        thread: ThreadId::new(support::THREAD).unwrap(),
        artifact_id: format!("artifact-{:032x}", 1),
        digest: "a".repeat(64),
    };
    let session = RendererSessionRef {
        core_epoch: 1,
        id: id(),
    };
    let named = |value: serde_json::Value| support::core_renderer_requests_in(&value);
    assert_eq!(
        named(
            serde_json::to_value(Command::Artifacts(ArtifactsCommand::OpenPreview {
                artifact: artifact.clone(),
                session: session.clone(),
                viewport: RendererViewport {
                    width: 10,
                    height: 10
                },
            }))
            .unwrap()
        ),
        ["open_preview"]
    );
    assert_eq!(
        named(
            serde_json::to_value(Command::Artifacts(ArtifactsCommand::BindArtifactContent {
                channel_id: id(),
                artifact: artifact.clone(),
            }))
            .unwrap()
        ),
        ["bind_artifact_content"]
    );
    assert_eq!(
        named(
            serde_json::to_value(Command::Browser(BrowserCommand::CreateRendererSession {}))
                .unwrap()
        ),
        ["create_renderer_session"]
    );
    assert_eq!(
        named(
            serde_json::to_value(Command::Browser(BrowserCommand::CloseRendererSession {
                session
            }))
            .unwrap()
        ),
        ["close_renderer_session"]
    );
    assert_eq!(
        named(serde_json::to_value(Query::Browser(BrowserQuery::GetRendererStatus {})).unwrap()),
        ["get_renderer_status"]
    );
    assert_eq!(
        named(
            serde_json::to_value(Query::Artifacts(
                workbench_protocol::namespaces::artifacts::ArtifactsQuery::Get { artifact }
            ))
            .unwrap()
        ),
        Vec::<String>::new()
    );
}

// Given: a conversation that presented a page larger than the source view shows, with a control
//        after its first 256 KiB, an image and a CSS background that the capture inlined, and
//        the isolation probes of the offline renderer (the network, a file, the clipboard, a
//        popup, WebRTC, a navigation)
// When: a window process started as the product starts it (its helper bound with
//       `bind_installed("gui")`) runs it in place from the conversation's card and then opens
//       it in the View pane from the card's Open in View, and with the pane does what a user does (the
//       page runs, click, paste, type, copy, resize, Notices, Capture, Inspect, close)
// Then: it all works, every probe was refused (the page, the Notices and the loopback listener
//       agree), and every connection of the window to the core, read to its end, sent no
//       request of the core's renderer or of the old preview and opened no data connection: the
//       core's renderer never started
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn both_open_entries_run_the_page_in_the_windows_own_helper_without_the_core_renderer() {
    support::use_real_helper();
    let (port, hits) = loopback_listener();
    let page = support::interactive_page(port);
    assert!(page.len() > support::PADDING_BYTES);
    let env = support::start_with(
        &[("page.html", page.into_bytes(), "text/html")],
        true,
        &[(support::ASSET, support::asset_png())],
    )
    .await;
    // The capture inlined the files: the stored page is self-contained.
    assert!(env.artifacts[0].1.inlined_assets.len() == 1);
    let tap = support::tap(&env, "entries");
    let watcher = data_peer::Peer::connect(&env.socket, "watcher").await;
    let dir = tempfile::tempdir().unwrap();
    let copy = support::gui_copy(dir.path(), "bound", true);

    let mut window = GuiProcess::start(&env, &tap, &copy, "entries", &dir.path().join("cfg"), &[]);
    window.until_line("card done").await;
    window.until_line("view done").await;
    window.until_line("done").await;
    window.finish().await;
    tap.settled().await;

    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    {
        let wire = tap.wire.lock().unwrap();
        assert!(
            wire.count("read_content") >= 2,
            "both entries read the page through the core's artifact query"
        );
        assert_eq!(wire.renderer_calls(), Vec::<String>::new());
        assert_eq!(wire.other_connections, 0, "no data connection was opened");
    }
    let status = core_renderer(&watcher).await;
    assert_eq!(status.phase, RendererPhase::Stopped, "{status:?}");
    assert_eq!(status.tabs_used, 0);
    assert_eq!(env.run_tabs(), 0);

    // The recording can tell: a client that opens a preview in the core's renderer through the
    // same tap (the old way, `open_preview`) is on it.
    let mut control = data_peer::Peer::connect(&tap.socket, "control").await;
    let session = control.session().await;
    control.open(&env.artifacts[0].0, &session).await;
    drop(control);
    tap.settled().await;
    let calls = tap.wire.lock().unwrap().renderer_calls();
    assert!(
        calls.iter().any(|call| call == "create_renderer_session")
            && calls.iter().any(|call| call == "open_preview"),
        "the tap missed the requests of the core's renderer: {calls:?}"
    );
}

// Given: windows whose renderer cannot be had: no guard bundle beside the executable, a caller
//        that was altered after it was bound, and a helper that is not where it is said to be
// When: each opens the page in the pane from the Artifacts view
// Then: the pane says why (each its own reason), shows the head of the page's source and says
//       it was cut at 256 KiB (what lies after is not shown), runs nothing (no process below
//       the window: no helper, no external viewer; the page reaches nothing) and asks the core's
//       renderer for nothing
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_window_without_its_renderer_shows_the_reason_and_the_source_and_starts_nothing() {
    support::use_real_helper();
    let (port, hits) = loopback_listener();
    let page = support::interactive_page(port);
    let env = support::start_with(
        &[("page.html", page.into_bytes(), "text/html")],
        true,
        &[(support::ASSET, support::asset_png())],
    )
    .await;
    let tap = support::tap(&env, "fallback");
    let watcher = data_peer::Peer::connect(&env.socket, "watcher").await;
    let dir = tempfile::tempdir().unwrap();
    let unbound = support::gui_copy(dir.path(), "unbound", false);
    let altered = support::gui_copy(dir.path(), "altered", true);
    {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&altered)
            .unwrap()
            .write_all(b"altered after binding")
            .unwrap();
    }
    let no_helper = support::gui_copy(dir.path(), "no-helper", true);
    let artifact = serde_json::to_string(&env.artifacts[0].0).unwrap();
    let mut reasons = Vec::new();
    for (name, copy, mut more) in [
        ("unbound", &unbound, vec![]),
        ("altered", &altered, vec![]),
        (
            "no-helper",
            &no_helper,
            vec![("EVORCH_RENDERER_EXEC", "/nonexistent/evorch-renderer")],
        ),
    ] {
        more.push(("EVORCH_E2E_CARD_ARTIFACT", artifact.as_str()));
        let mut window = GuiProcess::start(
            &env,
            &tap,
            copy,
            "fallback",
            &dir.path().join(format!("cfg-{name}")),
            &more,
        );
        let said = window.lines_until("fallback").await;
        let said = |key: &str| {
            said.iter()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| panic!("{name}: the window said no {key:?}: {said:?}"))
                .to_owned()
        };
        assert_eq!(said("cut "), "true", "{name}: the cut is not said");
        assert_eq!(
            said("mark "),
            "true",
            "{name}: the head of the source is not shown"
        );
        assert_eq!(
            said("tail "),
            "false",
            "{name}: what lies after 256 KiB is shown"
        );
        reasons.push((name, said("reason ")));
        assert_eq!(
            window.descendants(),
            Vec::<i32>::new(),
            "{name}: nothing was started"
        );
        window.finish().await;
    }
    tap.settled().await;
    // Each says why its own way.
    for ((name, reason), part) in reasons.iter().zip(FALLBACK_REASONS) {
        assert!(
            reason.starts_with("Offline preview unavailable: ") && reason.contains(part),
            "{name}: {reason:?} does not say {part:?}"
        );
    }
    assert!(
        reasons[0].1 != reasons[1].1
            && reasons[1].1 != reasons[2].1
            && reasons[0].1 != reasons[2].1,
        "the reasons are alike: {reasons:?}"
    );
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        tap.wire.lock().unwrap().renderer_calls(),
        Vec::<String>::new()
    );
    assert_eq!(tap.wire.lock().unwrap().other_connections, 0);
    let status = core_renderer(&watcher).await;
    assert_eq!(status.phase, RendererPhase::Stopped, "{status:?}");
    assert_eq!(env.run_tabs(), 0);
}

/// What each reason of the fallback says, in the order of the windows above.
const FALLBACK_REASONS: [&str; 3] = [
    "the guard bundle of this program could not be used: No such file or directory",
    "the guard bundle of this program could not be used: running caller ELF is not bound to guard bundle",
    "the renderer /nonexistent/evorch-renderer could not be started: No such file or directory",
];

// Given: two windows (processes) with a running preview each, and an agent's page in the core's
//        renderer
// When: one window is killed, and after everything below it has ended the test tells the other
//       window to resize
// Then: the killed window's helper and the processes below it have ended, the agent's page still
//       answers, and the other window's page reports the new size and the helper delivers a
//       frame after the resize (a frame that did not exist when the window was killed)
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_killed_window_takes_only_its_own_helper_with_it() {
    support::use_real_helper();
    let (port, _hits) = loopback_listener();
    let page = support::interactive_page(port).into_bytes();
    let env = support::start_with(
        &[("page.html", page.clone(), "text/html")],
        true,
        &[(support::ASSET, support::asset_png())],
    )
    .await;
    let agent = env
        .pages
        .open_artifact(support::RUN, page, &env.artifacts[0].1)
        .await
        .unwrap();
    agent.agent().snapshot().await.expect("the agent's page");
    let tap = support::tap(&env, "kill");
    let dir = tempfile::tempdir().unwrap();
    let copy = support::gui_copy(dir.path(), "bound", true);

    let mut target = GuiProcess::start(&env, &tap, &copy, "hold", &dir.path().join("cfg-a"), &[]);
    let mut bystander =
        GuiProcess::start(&env, &tap, &copy, "hold", &dir.path().join("cfg-b"), &[]);
    target.line_after("opened ").await;
    let width: u32 = bystander.line_after("opened ").await.parse().unwrap();
    let target_fds = observe(&target, Observe::WholeTree);
    let bystander_fds = observe(&bystander, Observe::ThroughRenderer);
    let assert_bystander_running = || {
        for (pid, fd) in &bystander_fds {
            assert!(!has_exited(fd), "bystander process {pid} exited");
        }
    };

    target.child.kill().unwrap();
    target.child.wait().unwrap();
    for (_, fd) in target_fds {
        exits(fd).await;
    }
    assert_bystander_running();
    agent
        .agent()
        .snapshot()
        .await
        .expect("the agent's page outlives a window");
    assert_eq!(env.run_tabs(), 1);

    // Only now is the other window told to change: its page can report the new size, and its
    // helper deliver a frame after it, only if both are alive and working.
    bystander.tell("resize 900");
    let resized: u32 = bystander.line_after("resized ").await.parse().unwrap();
    assert_ne!(resized, width);
    assert_bystander_running();
    agent
        .agent()
        .snapshot()
        .await
        .expect("the agent's page still answers");
    bystander.finish().await;
}

// Given: a conversation whose card presents a page, in a window with the product's renderer
// When: the card is in view, and later the Artifacts view's Open in View is pressed
// Then: the card gets its picture before any Open, from the window's own helper, with one
//       read of the page through the core; drawing again asks for nothing more; after the
//       capture no preview exists (no pane, no stream) and the core's renderer never started;
//       and Open then runs the page, which answers inspection, while the card keeps its picture.
//       Every isolation probe of the page is refused on the capture path as on the pane's
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_card_shows_its_page_before_open_and_open_then_runs_it() {
    support::use_real_helper();
    let (port, hits) = loopback_listener();
    let page = support::interactive_page(port);
    let env = support::start_with(
        &[("page.html", page.into_bytes(), "text/html")],
        true,
        &[(support::ASSET, support::asset_png())],
    )
    .await;
    let tap = support::tap(&env, "card");
    let watcher = data_peer::Peer::connect(&env.socket, "watcher").await;
    let dir = tempfile::tempdir().unwrap();
    let copy = support::gui_copy(dir.path(), "bound", true);

    let artifact = serde_json::to_string(&env.artifacts[0].0).unwrap();
    let mut window = GuiProcess::start(
        &env,
        &tap,
        &copy,
        "card",
        &dir.path().join("cfg"),
        &[("EVORCH_E2E_CARD_ARTIFACT", &artifact)],
    );
    if let Err(reason) = window.card_picture().await {
        // The window ends itself once it has said so; waiting for it leaves nothing running.
        window.until_line("done").await;
        window.finish().await;
        panic!("the card got no picture: {reason} (the cause is in the window's log above)");
    }
    let reads = tap.wire.lock().unwrap().count("read_content");
    assert!(reads >= 1, "the card's page was read through the core");
    window.until_line("rendered again").await;
    assert_eq!(
        tap.wire.lock().unwrap().count("read_content"),
        reads,
        "drawing the card again asked for nothing"
    );
    window.until_line("pane works").await;
    window.until_line("done").await;
    window.finish().await;
    tap.settled().await;

    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    {
        let wire = tap.wire.lock().unwrap();
        assert!(
            wire.count("read_content") > reads,
            "Open read the page again"
        );
        assert_eq!(wire.renderer_calls(), Vec::<String>::new());
        assert_eq!(wire.other_connections, 0);
    }
    let status = core_renderer(&watcher).await;
    assert_eq!(status.phase, RendererPhase::Stopped, "{status:?}");
    assert_eq!(status.tabs_used, 0);
    assert_eq!(env.run_tabs(), 0);
}

/// Starts a card window with `more` in its environment, whose card the window gives up, and
/// returns the reason the window says (the card's state, then what it means), after the window
/// has ended.
async fn reason_a_card_is_given_up(tap_name: &str, more: &[(&str, &str)]) -> String {
    support::use_real_helper();
    let (port, _hits) = loopback_listener();
    let page = support::interactive_page(port);
    let env = support::start_with(
        &[("page.html", page.into_bytes(), "text/html")],
        true,
        &[(support::ASSET, support::asset_png())],
    )
    .await;
    let tap = support::tap(&env, tap_name);
    let dir = tempfile::tempdir().unwrap();
    let copy = support::gui_copy(dir.path(), "bound", true);

    let artifact = serde_json::to_string(&env.artifacts[0].0).unwrap();
    let mut vars = vec![("EVORCH_E2E_CARD_ARTIFACT", artifact.as_str())];
    vars.extend_from_slice(more);
    let mut window = GuiProcess::start(&env, &tap, &copy, "card", &dir.path().join("cfg"), &vars);
    let reason = window
        .card_picture()
        .await
        .expect_err("the card is given up, it makes no picture");
    window.until_line("done").await;
    window.finish().await;
    tap.settled().await;
    reason
}

/// The reason is the card's state, a colon, and a text that says something.
fn assert_reason(reason: &str, state: &str) {
    let text = reason
        .strip_prefix(state)
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or_else(|| panic!("{reason:?} does not start with {state:?}: "));
    assert!(!text.trim().is_empty(), "{reason:?} says nothing");
}

// Given: a conversation whose card presents a page, in a window whose renderer cannot be started
//        (the failure comes before any page is loaded, so it does not depend on timing)
// When: the card is in view
// Then: the window reports that the card Failed, with a reason, instead of waiting for a picture
//       that will never come
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_card_that_failed_says_why_instead_of_waiting_for_a_picture() {
    let reason = reason_a_card_is_given_up(
        "card-failed",
        &[("EVORCH_RENDERER_EXEC", "/nonexistent/evorch-renderer")],
    )
    .await;
    assert_reason(&reason, "Failed");
}

// Given: a conversation whose card presents a page, in a window with no preview configured
// When: the card is in view
// Then: the window reports that the card is Unavailable, with a reason, at once
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_card_that_is_unavailable_says_why_instead_of_waiting_for_a_picture() {
    let reason =
        reason_a_card_is_given_up("card-unavailable", &[("EVORCH_E2E_NO_PREVIEW", "1")]).await;
    assert_reason(&reason, "Unavailable");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_pressed_card_runs_its_page_in_place_in_the_windows_own_helper() {
    support::use_real_helper();
    let (port, hits) = loopback_listener();
    let page = support::interactive_page(port);
    let env = support::start_with(
        &[("page.html", page.into_bytes(), "text/html")],
        true,
        &[(support::ASSET, support::asset_png())],
    )
    .await;
    let tap = support::tap(&env, "live");
    let watcher = data_peer::Peer::connect(&env.socket, "watcher").await;
    let dir = tempfile::tempdir().unwrap();
    let copy = support::gui_copy(dir.path(), "bound", true);

    let artifact = serde_json::to_string(&env.artifacts[0].0).unwrap();
    let mut window = GuiProcess::start(
        &env,
        &tap,
        &copy,
        "live",
        &dir.path().join("cfg"),
        &[("EVORCH_E2E_CARD_ARTIFACT", &artifact)],
    );
    if let Err(reason) = window.card_picture().await {
        window.until_line("done").await;
        window.finish().await;
        panic!("the card got no picture: {reason} (the cause is in the window's log above)");
    }
    window.until_line("live running").await;
    window.until_line("live stopped").await;
    window.until_line("done").await;
    window.finish().await;
    tap.settled().await;

    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    {
        let wire = tap.wire.lock().unwrap();
        assert_eq!(wire.renderer_calls(), Vec::<String>::new());
        assert_eq!(wire.other_connections, 0);
    }
    let status = core_renderer(&watcher).await;
    assert_eq!(status.phase, RendererPhase::Stopped, "{status:?}");
    assert_eq!(status.tabs_used, 0);
    assert_eq!(env.run_tabs(), 0);
}
