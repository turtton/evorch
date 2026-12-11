use super::profile::Profile;
use super::*;

mod gate;
mod ipc;
mod snapshot;

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::fd::OwnedFd,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, sync_channel},
};

use renderer_ipc::{CloseReason, ids::RendererGeneration};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{FlockOperation, flock},
    process::{Signal, pidfd_send_signal},
};
use serde_json::{Value, json};

const SCOPE: Scope = Scope {
    connection: 1,
    selection: 1,
};
const VIEW: Viewport = Viewport {
    width: 320,
    height: 240,
};
const FIXTURE: &str = "EVORCH_GUI_TEST_RENDERER";

fn page(html: impl Into<Vec<u8>>) -> Open {
    Open {
        html: html.into(),
        viewport: VIEW,
        frame_rate: 30,
        timeout_ms: 10_000,
    }
}

fn next_state(open: Open) -> (LocalPreview, Tab) {
    // Inspect the mailbox directly: in-flight states do not depend on wall
    // time or on how the OS schedules a helper process.
    let owner = LocalPreview {
        shared: Arc::new(Shared::default()),
        worker: None,
    };
    owner.set_scope(Some(SCOPE));
    let tab = owner.open(SCOPE, open).unwrap();
    (owner, tab)
}

#[test]
fn cancelled_in_flight_open_reserves_slot_and_old_scopes_cannot_reuse_it() {
    let (owner, first) = next_state(page(b"first"));
    let mut tabs = vec![first];
    for _ in 1..MAX_TABS {
        tabs.push(owner.open(SCOPE, page(b"other")).unwrap());
    }
    let first_id = tabs[0].id;
    assert!(
        matches!(owner.shared.state.lock().unwrap().next(), Some((id, Work::Open(_))) if id == first_id)
    );
    owner.set_scope(Some(Scope {
        selection: 2,
        ..SCOPE
    }));
    let again = Scope {
        selection: 3,
        ..SCOPE
    };
    owner.set_scope(Some(again));
    assert!(matches!(
        owner.open(SCOPE, page(b"stale")),
        Err(Error::Cancelled)
    ));
    assert!(matches!(owner.open(again, page(b"new")), Err(Error::Full)));
    commit_update(&owner.shared, first_id, Update::Opened(VIEW));
    commit_update(
        &owner.shared,
        first_id,
        Update::Action(Ok(ActionResult::Capture(vec![1]))),
    );
    assert!(tabs[0].take_result().is_none());
    assert!(
        tabs.iter()
            .all(|tab| matches!(tab.status(), Status::Ended(Error::Cancelled)))
    );
    assert!(
        matches!(owner.shared.state.lock().unwrap().next(), Some((id, Work::Close { submitted: true })) if id == first_id)
    );
    finish_tab(&owner.shared, first_id, Error::Cancelled);
    let replacement = owner.open(again, page(b"new")).unwrap();
    assert!(replacement.id > tabs[MAX_TABS - 1].id);
    assert!(tabs[0].take_frame().is_none());
    owner.set_scope(None);
    assert!(matches!(
        replacement.status(),
        Status::Ended(Error::Cancelled)
    ));
}

#[test]
fn mailbox_disables_hidden_streams_and_preserves_ordered_input() {
    let (owner, tab) = next_state(page(b"first"));
    {
        let mut state = owner.shared.state.lock().unwrap();
        assert!(matches!(state.next(), Some((_, Work::Open(_)))));
        let slot = state.tabs.get_mut(&tab.id).unwrap();
        slot.opened = true;
        slot.streaming = true;
    }
    let next = || owner.shared.state.lock().unwrap().next().unwrap().1;
    assert!(matches!(next(), Work::Streaming(false)));
    tab.set_visible(true);
    tab.resize(Viewport {
        width: 10,
        height: 20,
    });
    tab.resize(VIEW);
    assert!(matches!(next(), Work::Resize(VIEW)));
    for x in [1., 2.] {
        tab.input(Input::Move {
            x,
            y: 0.,
            buttons: 0,
        });
    }
    tab.input(Input::ImeSet {
        text: "あ".into(),
        start: 0,
        end: 1,
    });
    tab.input(Input::Insert { text: "あ".into() });
    assert!(matches!(next(), Work::Input(Input::Move { x: 2., .. })));
    assert!(matches!(next(), Work::Input(Input::ImeSet { .. })));
    assert!(matches!(next(), Work::Input(Input::Insert { .. })));
    assert!(owner.shared.state.lock().unwrap().next().is_none());

    owner.set_scope(None);
    // Even a late enable acknowledgement cannot leave the stream running while
    // a cancelled tab waits for CloseSession.
    commit_update(&owner.shared, tab.id, Update::Streaming(true));
    assert!(matches!(next(), Work::Streaming(false)));
    commit_update(&owner.shared, tab.id, Update::Streaming(false));
    assert!(matches!(next(), Work::Close { submitted: true }));
    assert!(matches!(tab.status(), Status::Ended(Error::Cancelled)));
}

#[test]
fn the_idle_deadline_is_thirty_seconds_after_the_last_tab() {
    let mut worker = Worker::default();
    // Advance an injected clock independently of wall time.
    let start = Instant::now();
    let deadline = start + Duration::from_secs(30);
    assert!(!worker.idle_expired(start));
    assert!(!worker.idle_expired(deadline - Duration::from_nanos(1)));
    assert!(worker.idle_expired(deadline));
}

#[test]
fn profile_collection_protects_both_leases_and_unidentified_entries() {
    let dir = tempfile::tempdir().unwrap();
    let mut live = Profile::create(dir.path()).unwrap();
    live.safe_to_remove = false;
    live.confirm().unwrap();
    let path = live.path.clone();
    let helper_lease = fs::File::open(path.join("owner.lock")).unwrap();
    flock(&helper_lease, FlockOperation::LockShared).unwrap();
    let mut incomplete = Profile::create(dir.path()).unwrap();
    incomplete.safe_to_remove = false;
    let incomplete_path = incomplete.path.clone();
    drop(incomplete);
    let root = path.parent().unwrap();
    let symlink = root.join(uuid::Uuid::new_v4().to_string());
    std::os::unix::fs::symlink(&path, &symlink).unwrap();
    drop(Profile::create(dir.path()).unwrap());
    assert!(path.is_dir());
    drop(live);
    drop(Profile::create(dir.path()).unwrap());
    assert!(
        path.is_dir(),
        "a helper lease protects the profile after GUI death"
    );
    drop(helper_lease);
    drop(Profile::create(dir.path()).unwrap());
    assert!(!path.exists());
    assert!(incomplete_path.is_dir() && symlink.symlink_metadata().unwrap().is_symlink());
}

fn runtime() -> process_guard::GuardRuntime {
    let path =
        std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE").expect("prepare a guard test bundle");
    process_guard::GuardRuntime::from_bundle(Path::new(&path)).unwrap()
}

fn cef() -> Launcher {
    Launcher::Injected {
        runtime: runtime(),
        executable: std::env::var_os(FIXTURE)
            .expect("set EVORCH_GUI_TEST_RENDERER")
            .into(),
    }
}

fn local_owner(dir: &Path, launcher: Launcher) -> (LocalPreview, Receiver<()>) {
    let (wake, events) = sync_channel(1);
    let owner = LocalPreview::start(
        dir.into(),
        move || {
            let _ = wake.try_send(());
        },
        launcher,
        None,
    )
    .unwrap();
    owner.set_scope(Some(SCOPE));
    (owner, events)
}

fn next<T>(events: &Receiver<()>, mut read: impl FnMut() -> Option<T>) -> T {
    loop {
        if let Some(value) = read() {
            return value;
        }
        events.recv().unwrap();
    }
}

fn ready(tab: &Tab, events: &Receiver<()>) {
    next(events, || match tab.status() {
        Status::Opening => None,
        Status::Ready(viewport) => {
            assert_eq!(viewport, VIEW);
            Some(())
        }
        Status::Ended(error) => panic!("{error}"),
    });
}

#[test]
fn an_unbound_gui_returns_an_open_error_without_spawning() {
    let dir = tempfile::tempdir().unwrap();
    let (wake, events) = sync_channel(1);
    let owner = LocalPreview::new(dir.path().into(), move || {
        let _ = wake.try_send(());
    })
    .unwrap();
    assert!(
        matches!(LocalPreview::new(dir.path().into(), || {}), Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists)
    );
    owner.set_scope(Some(SCOPE));
    let tab = owner.open(SCOPE, page(b"never sent")).ok().unwrap();
    next(&events, || match tab.status() {
        Status::Opening => None,
        Status::Ended(Error::Start(_)) => Some(()),
        other => panic!("unexpected status: {other:?}"),
    });
    owner.shutdown().join().unwrap();
    assert!(!dir.path().join("gui-preview-profiles").exists());
}

#[test]
#[ignore = "requires a sealed process-guard test bundle (without CEF)"]
fn repeated_helper_exec_failures_do_not_leave_a_profile() {
    let dir = tempfile::tempdir().unwrap();
    let (owner, events) = local_owner(
        dir.path(),
        Launcher::Injected {
            executable: dir.path().join("missing-helper"),
            runtime: runtime(),
        },
    );
    for _ in 0..4 {
        let tab = owner.open(SCOPE, page(b"not sent")).ok().unwrap();
        next(&events, || match tab.status() {
            Status::Opening => None,
            Status::Ended(Error::Start(_)) => Some(()),
            other => panic!("unexpected status: {other:?}"),
        });
    }
    owner.shutdown().join().unwrap();
    assert_eq!(profiles(dir.path()), 0);
}

fn profiles(dir: &Path) -> usize {
    fs::read_dir(dir.join("gui-preview-profiles"))
        .unwrap()
        .count()
}

#[test]
#[ignore = "real CEF: build both renderer binaries and set EVORCH_GUI_TEST_RENDERER"]
fn cef_local_owner_streams_captures_and_joins_on_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let (owner, events) = local_owner(dir.path(), cef());
    let tab = owner
        .open(SCOPE, page(b"<body style='background:#369'>"))
        .ok()
        .unwrap();
    ready(&tab, &events);
    tab.set_visible(true);
    let frame = next(&events, || tab.take_frame());
    assert_eq!((frame.width, frame.height), (VIEW.width, VIEW.height));
    let at = frame.bgra.len() / 2;
    assert_eq!(&frame.bgra[at..at + 4], &[0x99, 0x66, 0x33, 0xff]);
    tab.set_visible(false);
    assert!(tab.request(Action::Capture { timeout_ms: 10_000 }));
    match next(&events, || tab.take_result()).unwrap() {
        ActionResult::Capture(png) => assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n"),
        _ => panic!("expected a PNG"),
    }
    assert!(tab.take_frame().is_none());
    tab.set_visible(true);
    let profile = || {
        let mut entries = fs::read_dir(dir.path().join("gui-preview-profiles")).unwrap();
        let path = entries.next().unwrap().unwrap().path();
        assert!(entries.next().is_none());
        path
    };
    let generation_profile = profile();
    assert_eq!(next(&events, || tab.take_frame()).tab, tab.id);
    drop(tab);
    let reopened = owner
        .open(SCOPE, page(b"<body>same helper</body>"))
        .unwrap();
    ready(&reopened, &events);
    reopened.set_visible(true);
    assert_eq!(next(&events, || reopened.take_frame()).tab, reopened.id);
    assert_eq!(profile(), generation_profile);
    owner.shutdown().join().unwrap();
    assert_eq!(profiles(dir.path()), 0);
}

fn open_real(generation: &Generation, html: &[u8]) {
    generation
        .client()
        .open_artifact(
            OpenArtifact {
                session: SessionId(1),
                tab: TabId(1),
                viewport: VIEW,
                frame_rate: 30,
                timeout_ms: 10_000,
                files: vec![BundleFile {
                    path: "index.html".into(),
                    mime: "text/html".into(),
                    len: html.len() as u64,
                }],
            },
            html,
        )
        .unwrap();
}

fn evaluate(generation: &Generation, expression: &str) -> Value {
    let response = generation
        .client()
        .cdp(
            TabId(1),
            "Runtime.evaluate",
            json!({ "expression": expression, "awaitPromise": true, "returnByValue": true }),
            10_000,
        )
        .unwrap();
    assert!(response.get("exceptionDetails").is_none(), "{response}");
    response["result"]["value"].clone()
}

fn verify_offline(generation: &Generation) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let fixture = Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("../browser-cef/tests/fixtures/leak.html");
    let html = fs::read_to_string(fixture).unwrap()
        .replace("__PORT__", &listener.local_addr().unwrap().port().to_string())
        .replace("</body>", r#"<img id="embedded" src="data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='4'%20height='4'/%3E"></body>"#);
    open_real(generation, html.as_bytes());
    let report = evaluate(
        generation,
        r#"new Promise(resolve => {
        const read = () => {
            if (!document.title.startsWith("{")) return;
            observer.disconnect();
            Promise.resolve().then(() => navigator.clipboard.readText()).then(
                () => finish(true), () => finish(false));
        };
        const finish = clipboard => resolve({
            ...JSON.parse(document.title), clipboard,
            origin: location.origin,
            embedded: document.getElementById("embedded").naturalWidth
        });
        const observer = new MutationObserver(read);
        observer.observe(document.head, { subtree: true, childList: true });
        read();
    })"#,
    );
    assert_eq!(report["leaked"], json!([]), "{report}");
    assert!(report["violations"].as_u64().unwrap() > 0, "{report}");
    assert_eq!(report["origin"], "https://artifact.evorch.invalid");
    assert_eq!(report["embedded"], 4);
    assert_eq!(report["clipboard"], false);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let notices = generation.client().take_notices(TabId(1)).unwrap();
    // Notices redact paths, so check the blocked origin.
    assert!(
        notices
            .blocked
            .iter()
            .any(|line| line.starts_with("navigation http://127.0.0.1:")),
        "{notices:?}"
    );
}

fn list(dir: impl AsRef<Path>) -> usize {
    fs::read_dir(dir).unwrap().count()
}

fn pidfd(pid: i32) -> OwnedFd {
    process_guard::pidfd_open(pid).unwrap()
}

fn descendants(pid: i32) -> Vec<OwnedFd> {
    fn walk(pid: i32, found: &mut Vec<OwnedFd>) {
        for task in fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let data = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            for child in data
                .split_whitespace()
                .filter_map(|v| v.parse::<i32>().ok())
            {
                if let Ok(fd) = process_guard::pidfd_open(child) {
                    found.push(fd);
                    walk(child, found);
                }
            }
        }
    }
    let mut found = Vec::new();
    walk(pid, &mut found);
    assert!(!found.is_empty(), "observe at least one CEF descendant");
    found
}

fn exited(fd: &OwnedFd, timeout: Option<&Timespec>) -> bool {
    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    loop {
        match poll(&mut fds, timeout) {
            Err(rustix::io::Errno::INTR) => {}
            result => return result.unwrap() == 1,
        }
    }
}

#[test]
#[ignore = "subprocess fixture for cef_gui_owner_death_reaps_its_group_only"]
fn cef_owner_process() {
    let Some(dir) = std::env::var_os("EVORCH_GUI_TEST_OWNER_DIR").map(PathBuf::from) else {
        return;
    };
    let launcher = cef();
    let probe = tempfile::NamedTempFile::new_in(&dir).unwrap();
    // dup(2), unlike try_clone, deliberately creates an inheritable FD.
    let _inheritable = rustix::io::dup(probe.as_file()).unwrap();
    let threads = list("/proc/self/task");
    let fds = list("/proc/self/fd");
    for serial in 1..=2 {
        let generation = launcher
            .start(
                &dir,
                ClientConfig::new(RendererGeneration(serial)),
                &Arc::default(),
            )
            .unwrap();
        if serial == 1 {
            verify_offline(&generation);
        } else {
            open_real(&generation, b"<body>EOF</body>");
        }
        let target = generation.target();
        let child_fds = fs::read_dir(format!("/proc/{target}/fd")).unwrap();
        assert!(
            child_fds
                .flatten()
                .filter_map(|fd| fs::read_link(fd.path()).ok())
                .all(|path| path != probe.path())
        );
        let env = fs::read(format!("/proc/{target}/environ")).unwrap();
        assert!(!env.split(|&b| b == 0).any(|entry| {
            [
                b"DISPLAY=".as_slice(),
                b"GUI_TEST_TOKEN=",
                b"EVORCH_CEF_NO_SANDBOX=",
            ]
            .iter()
            .any(|key| entry.starts_with(key))
        }));
        let mut processes = descendants(target);
        processes.push(pidfd(target));
        if serial == 2 {
            generation.client().close();
            assert_eq!(generation.client().closed(), Some(CloseReason::LocalClose));
        }
        let stopped = generation.stop().unwrap();
        assert!(stopped.status.success() && !stopped.forced, "{stopped:?}");
        assert!(processes.iter().all(|fd| exited(fd, None)));
        drop(processes);
        // There are two IPC readers. A joined task can still be visible in
        // procfs until the kernel finishes releasing it, so use the liveness
        // check below rather than counting disappearing procfs entries.
        assert!(executing_tasks() <= threads);
        assert_eq!(list("/proc/self/fd"), fds);
        assert_eq!(profiles(&dir), 0);
    }
    let generation = launcher
        .start(
            &dir,
            ClientConfig::new(RendererGeneration(3)),
            &Arc::default(),
        )
        .unwrap();
    open_real(
        &generation,
        b"<body>live until the fixture owner exits</body>",
    );
    println!("preview-pid={}", generation.target());
    std::io::stdout().flush().unwrap();
    let _ = std::io::stdin().read(&mut [0u8]);
    assert!(generation.stop().unwrap().status.success());
}

fn executing_tasks() -> usize {
    fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter(|entry| {
            fs::read_to_string(entry.path().join("status")).is_ok_and(|status| {
                !status.lines().any(|line| {
                    line.strip_prefix("State:")
                        .is_some_and(|state| state.trim_start().starts_with(['X', 'Z']))
                })
            })
        })
        .count()
}

struct FixtureOwner(Child);

impl Drop for FixtureOwner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fixture_owner(dir: &Path) -> (FixtureOwner, i32) {
    let fixture = concat!(module_path!(), "::cef_owner_process")
        .strip_prefix("gui::")
        .unwrap();
    let mut owner = FixtureOwner(
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--nocapture", "--exact", fixture])
            .env("EVORCH_GUI_TEST_OWNER_DIR", dir)
            .env("EVORCH_CEF_NO_SANDBOX", "1")
            .env("DISPLAY", ":fixture")
            .env("GUI_TEST_TOKEN", "not inherited")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdout = BufReader::new(owner.0.stdout.take().unwrap());
    let mut line = String::new();
    while stdout.read_line(&mut line).unwrap() != 0 {
        if let Some(pid) = line.trim_end().strip_prefix("preview-pid=") {
            // The subprocess also prints its test result on ordinary exit.
            // Keep that pipe open while waiting for the fixture.
            owner.0.stdout = Some(stdout.into_inner());
            return (owner, pid.parse().unwrap());
        }
        line.clear();
    }
    panic!(
        "CEF fixture exited before it became ready: {:?}",
        owner.0.wait().unwrap()
    );
}

#[test]
#[ignore = "real CEF: build both renderer binaries and set EVORCH_GUI_TEST_RENDERER"]
fn cef_gui_owner_death_reaps_its_group_only() {
    let data = tempfile::tempdir().unwrap();
    let sibling_data = tempfile::tempdir().unwrap();
    let (mut owner, target) = fixture_owner(data.path());
    let (mut sibling, sibling_target) = fixture_owner(sibling_data.path());
    let target_fd = pidfd(target);
    let sibling_fd = pidfd(sibling_target);
    let children = descendants(target);
    pidfd_send_signal(&target_fd, Signal::STOP).unwrap();
    owner.0.kill().unwrap();
    assert!(!owner.0.wait().unwrap().success());
    assert!(exited(&target_fd, None));
    assert!(children.iter().all(|fd| exited(fd, None)));
    assert!(!exited(
        &sibling_fd,
        Some(&Timespec {
            tv_sec: 0,
            tv_nsec: 0
        })
    ));
    assert_eq!(profiles(data.path()), 1);
    drop(Profile::create(data.path()).unwrap());
    assert_eq!(profiles(data.path()), 0);
    drop(sibling.0.stdin.take());
    assert!(sibling.0.wait().unwrap().success());
    assert_eq!(profiles(sibling_data.path()), 0);
}

#[test]
#[ignore = "real CEF: build both renderer binaries and set EVORCH_GUI_TEST_RENDERER"]
fn cef_unresponsive_shutdown_forces_the_guard_group() {
    let dir = tempfile::tempdir().unwrap();
    let generation = cef()
        .start(
            dir.path(),
            ClientConfig::new(RendererGeneration(1)),
            &Arc::default(),
        )
        .unwrap();
    open_real(&generation, b"<body>stopped helper</body>");
    let target = pidfd(generation.target());
    let children = descendants(generation.target());
    pidfd_send_signal(&target, Signal::STOP).unwrap();
    let stopped = generation.stop().unwrap();
    assert!(stopped.forced && !stopped.status.success(), "{stopped:?}");
    assert!(exited(&target, None));
    assert!(children.iter().all(|fd| exited(fd, None)));
    assert_eq!(profiles(dir.path()), 0);
}

// Given: the four places taken by tabs
// When: one is dropped (its close not yet confirmed by the helper), then the helper confirms it
// Then: the room is Full while all four stay open, Closing while the close is unconfirmed (an
//       Open is still refused then, as before), and Free once it is confirmed
#[test]
fn pane_room_tells_a_close_in_progress_from_places_that_stay_taken() {
    let owner = LocalPreview::detached();
    owner.set_scope(Some(SCOPE));
    assert_eq!(owner.pane_room(SCOPE), PaneRoom::Free);
    let mut tabs: Vec<_> = (0..MAX_TABS)
        .map(|_| owner.open(SCOPE, page(b"p")).unwrap())
        .collect();
    assert_eq!(owner.pane_room(SCOPE), PaneRoom::Full);
    let ended = tabs.pop().unwrap();
    let ended_id = ended.id;
    drop(ended);
    assert_eq!(owner.pane_room(SCOPE), PaneRoom::Closing);
    assert!(matches!(owner.open(SCOPE, page(b"x")), Err(Error::Full)));
    assert!(matches!(
        owner.serve_next_holding_close(),
        Some(fake::Served::Closing { tab }) if tab == ended_id
    ));
    assert_eq!(
        owner.pane_room(SCOPE),
        PaneRoom::Closing,
        "taken by the helper is not confirmed"
    );
    owner.close_done(ended_id);
    assert_eq!(owner.pane_room(SCOPE), PaneRoom::Free);
    assert!(owner.open(SCOPE, page(b"x")).is_ok());
}
