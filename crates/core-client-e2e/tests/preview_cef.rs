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

/// Opens the artifact from the conversation by clicks and waits until its picture is on screen.
async fn open_from_the_conversation(window: &mut Window) {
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
    click(window, "page.html  (");
    say("artifacts: the body");
    // The choice is taken within the frame of the click: the artifact is opened under its
    // title (an exact label; the row's label is longer). A click that did not land fails here
    // by itself, not as a wait for a body that was never asked for.
    assert!(
        shows_exact(window, "page.html"),
        "the click on the artifact row was not taken"
    );
    window.until(|w| shows_exact(w, "Open preview")).await;
    window.until(|w| shows(w, "<!doctype html>")).await;
    click_exact(window, "Open preview");
    picture_on_screen(window).await;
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

// ---- one window of the core-client page, in a process of its own ----------------------------

fn say(line: impl std::fmt::Display) {
    println!("window: {line}");
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

/// Opens the artifact from the card its conversation shows (the card's Open button).
async fn open_from_the_card(window: &mut Window) {
    window.until(|w| shows_exact(w, "Open page.html")).await;
    click_exact(window, "Open page.html");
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

/// What a user does with an open preview: the page runs (its image, its CSS background, its
/// script, with the network refused), a click, a paste (which is not forwarded), a key and a text
/// reach it, a resize reaches it, and Notices, Capture and Inspect are answered.
async fn drive(window: &mut Window) {
    say("drive: the page runs");
    inspect_until(window, |w| {
        ["img=ok", "css=ok", "net=blocked", "rtc=removed"]
            .iter()
            .all(|report| shows(w, report))
    })
    .await;
    assert!(!shows(window, "LEAK"), "the page reached the network");
    let width = reported_width(window).expect("the page reports its width");

    say("drive: click, paste, key, text");
    click_page(window);
    window.harness.event(egui::Event::Paste("pasted".into()));
    window.harness.key_press(egui::Key::K);
    window.harness.event(egui::Event::Text("k".into()));
    window.harness.run_steps(4);
    inspect_until(window, |w| {
        ["click=yes", "key=k", "typed="]
            .iter()
            .all(|report| shows(w, report))
    })
    .await;
    // The paste came first and was not forwarded: the only text the page got is the typed one.
    assert!(shows(window, "typed=k"));
    assert!(!shows(window, "pasted"));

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

    say("drive: capture");
    click_exact(window, "Capture");
    window.until(|w| shows(w, "Captured image")).await;
}

async fn close_the_preview(window: &mut Window, title: &str) {
    click(window, &format!("Close {title}"));
    window
        .until(|w| w.pictures_shown() == 0 && shows(w, "No preview is open"))
        .await;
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
    let mut window = open_window_with(
        connect,
        egui::vec2(1100.0, 1500.0),
        None::<NoRenderer>,
        Preview::Product(config),
    );
    match mode.as_str() {
        // Both entries, one after the other, each with everything a user does.
        "entries" => {
            open_from_the_card(&mut window).await;
            picture_on_screen(&mut window).await;
            drive(&mut window).await;
            // A card names an artifact by its reference only: that is the title of its preview.
            close_the_preview(&mut window, "artifact-").await;
            say("card done");
            // The resize of the first entry narrowed the page; the second starts from its size.
            window.harness.set_size(egui::vec2(1100.0, 1500.0));
            window.harness.run_steps(4);
            open_from_the_conversation(&mut window).await;
            drive(&mut window).await;
            close_the_preview(&mut window, "artifact-").await;
            say("artifacts done");
        }
        // A preview that runs until the process is told to end, and says how many frames of it
        // were shown.
        "hold" => {
            open_from_the_card(&mut window).await;
            picture_on_screen(&mut window).await;
            say("opened");
            let mut last = 0;
            tokio::select! {
                () = until_stdin_closes() => {}
                () = window.until(|w| {
                    let shown = w.frames_shown();
                    if shown != last {
                        last = shown;
                        say(format!("frames {shown}"));
                    }
                    false
                }) => {}
            }
        }
        // A window whose renderer cannot be had: the pane says why and shows the page's source.
        "fallback" => {
            open_from_the_card(&mut window).await;
            window.until(|w| shows(w, "Showing the HTML source")).await;
            assert!(shows(&window, "Offline preview unavailable"));
            assert!(shows(&window, "Showing the first 256 KiB"));
            assert_eq!(window.pictures_shown(), 0);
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
        loop {
            let line = self.line().await;
            if line == expected {
                return;
            }
        }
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
        descendants(self.child.id() as i32)
    }
}

fn descendants(pid: i32) -> Vec<i32> {
    let mut found = Vec::new();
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
                found.push(child);
                pending.push(child);
            }
        }
    }
    found
}

fn pidfd(pid: i32) -> OwnedFd {
    // SAFETY: pidfd_open returns a new descriptor that nothing else owns.
    unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32;
        assert!(
            fd >= 0,
            "pidfd_open({pid}): {}",
            std::io::Error::last_os_error()
        );
        OwnedFd::from_raw_fd(fd)
    }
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

// Given: a conversation that presented a page larger than the source view shows, with a control
//        after its first 256 KiB, an image and a CSS background that the capture inlined, and
//        scripts that try the network
// When: a window process started as the product starts it (its helper bound with
//       `bind_installed("gui")`) opens it from the conversation's card and, after closing it,
//       from the Artifacts view, and with each does what a user does (the page runs, a click,
//       a paste, a key, a resize, Notices, Capture, Inspect, close)
// Then: it all works, the page reached neither the loopback nor an external peer, and the
//       window's connection to the core sent no renderer request at all and opened no data
//       connection: the core's renderer never started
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
    window.until_line("artifacts done").await;
    window.until_line("done").await;
    window.finish().await;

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
    // The recording can tell: the same kind of request from another client is on it.
    let control = data_peer::Peer::connect(&tap.socket, "control").await;
    core_renderer(&control).await;
    assert!(
        !tap.wire.lock().unwrap().renderer_calls().is_empty(),
        "the tap does not record renderer requests"
    );
    let status = core_renderer(&watcher).await;
    assert_eq!(status.phase, RendererPhase::Stopped, "{status:?}");
    assert_eq!(status.tabs_used, 0);
    assert_eq!(env.run_tabs(), 0);
}

// Given: windows whose renderer cannot be had: no guard bundle beside the executable, a caller
//        that was altered after it was bound, and a helper that is not where it is said to be
// When: each opens the page from the card
// Then: the pane says why, shows the page's source, cut at 256 KiB, runs nothing (no process
//       below the window: no helper, no external viewer) and asks the core's renderer for nothing
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_window_without_its_renderer_shows_the_reason_and_the_source_and_starts_nothing() {
    support::use_real_helper();
    let (port, _hits) = loopback_listener();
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
    for (name, copy, more) in [
        ("unbound", &unbound, vec![]),
        ("altered", &altered, vec![]),
        (
            "no-helper",
            &no_helper,
            vec![("EVORCH_RENDERER_EXEC", "/nonexistent/evorch-renderer")],
        ),
    ] {
        let mut window = GuiProcess::start(
            &env,
            &tap,
            copy,
            "fallback",
            &dir.path().join(format!("cfg-{name}")),
            &more,
        );
        window.until_line("fallback").await;
        assert_eq!(
            window.descendants(),
            Vec::<i32>::new(),
            "{name}: nothing was started"
        );
        window.finish().await;
    }
    assert_eq!(
        tap.wire.lock().unwrap().renderer_calls(),
        Vec::<String>::new()
    );
    let status = core_renderer(&watcher).await;
    assert_eq!(status.phase, RendererPhase::Stopped, "{status:?}");
    assert_eq!(env.run_tabs(), 0);
}

// Given: two windows (processes) with a running preview each, and an agent's page in the core's
//        renderer
// When: one window is killed
// Then: its helper and the processes below it end, the agent's page still answers, and the
//       other window's preview goes on showing new frames
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires actual CEF; the cef-e2e job supplies EVORCH_RENDERER_EXE and the guard bundle"]
async fn a_killed_window_takes_only_its_own_helper_with_it() {
    support::use_real_helper();
    let page = support::STAMP_PAGE.as_bytes().to_vec();
    let env = support::start_with(&[("page.html", page.clone(), "text/html")], true, &[]).await;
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
    target.until_line("opened").await;
    bystander.until_line("opened").await;
    let target_tree = target.descendants();
    let bystander_tree = bystander.descendants();
    assert!(!target_tree.is_empty() && !bystander_tree.is_empty());
    let target_fds: Vec<OwnedFd> = target_tree.into_iter().map(pidfd).collect();
    let bystander_fds: Vec<OwnedFd> = bystander_tree.into_iter().map(pidfd).collect();

    target.child.kill().unwrap();
    target.child.wait().unwrap();
    for fd in target_fds {
        exits(fd).await;
    }
    assert!(bystander_fds.iter().all(|fd| !has_exited(fd)));
    agent
        .agent()
        .snapshot()
        .await
        .expect("the agent's page outlives a window");
    assert_eq!(env.run_tabs(), 1);

    // The other window's preview still advances: frames shown after the kill and after
    // everything below the killed window ended.
    let mut seen = 0;
    while let Ok(line) = bystander.lines.try_recv() {
        seen = frames_of(&line).unwrap_or(seen);
    }
    loop {
        if let Some(frames) = frames_of(&bystander.line().await)
            && frames > seen
        {
            break;
        }
    }
    bystander.finish().await;
}

fn frames_of(line: &str) -> Option<u64> {
    line.strip_prefix("frames ")?.parse().ok()
}
