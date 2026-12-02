//! The card snapshot against a real renderer server (`renderer_ipc::serve_in_thread`) whose
//! backend records what it is asked and can hold an Open. Every wait is on a change the owner
//! or the backend announces; no test reads a clock.
use std::{
    collections::BTreeSet,
    sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel},
};

use renderer_ipc::{
    Backend, BackendContext, ExitReason, Notices, RemoteError, ServeConfig, serve_in_thread,
};

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Open {
        tab: TabId,
        viewport: Viewport,
        frame_rate: u8,
        timeout_ms: u32,
        held: bool,
    },
    Capture {
        tab: TabId,
        timeout_ms: u64,
    },
    Close(TabId),
    Cdp(TabId),
}

struct Recorder {
    calls: Arc<Mutex<Vec<Call>>>,
    open: Arc<Mutex<BTreeSet<TabId>>>,
    entered: SyncSender<TabId>,
    release: Mutex<Receiver<()>>,
    input_seen: SyncSender<()>,
}

/// An Open of a page that says `hold` waits inside the backend until the test releases it.
const HOLD: &[u8] = b"hold";

impl Backend for Recorder {
    fn open_artifact(
        &self,
        open: &renderer_ipc::OpenArtifact,
        files: Vec<(String, String, Vec<u8>)>,
    ) -> Result<Viewport, RemoteError> {
        let held = files[0].2.windows(HOLD.len()).any(|w| w == HOLD);
        self.calls.lock().unwrap().push(Call::Open {
            tab: open.tab,
            viewport: open.viewport,
            frame_rate: open.frame_rate,
            timeout_ms: open.timeout_ms,
            held,
        });
        if held {
            self.entered.send(open.tab).unwrap();
            self.release.lock().unwrap().recv().unwrap();
        }
        self.open.lock().unwrap().insert(open.tab);
        Ok(open.viewport)
    }

    fn resize(&self, _tab: TabId, _viewport: Viewport) -> Result<(), RemoteError> {
        Ok(())
    }

    fn set_streaming(&self, _tab: TabId, _enabled: bool) -> Result<(), RemoteError> {
        Ok(())
    }

    fn capture(&self, tab: TabId, timeout: Duration) -> Result<Vec<u8>, RemoteError> {
        self.calls.lock().unwrap().push(Call::Capture {
            tab,
            timeout_ms: timeout.as_millis() as u64,
        });
        Ok(b"\x89PNG\r\n\x1a\nfake".to_vec())
    }

    fn cdp(
        &self,
        tab: TabId,
        _method: &str,
        _params: Value,
        _timeout: Duration,
    ) -> Result<Value, RemoteError> {
        self.calls.lock().unwrap().push(Call::Cdp(tab));
        let _ = self.input_seen.try_send(());
        Ok(Value::Null)
    }

    fn settle(&self, _tab: TabId, _timeout: Duration) -> Result<(), RemoteError> {
        Ok(())
    }

    fn take_notices(&self, _tab: TabId) -> Result<Notices, RemoteError> {
        Ok(Notices::default())
    }

    fn close_tab(&self, tab: TabId) {
        self.calls.lock().unwrap().push(Call::Close(tab));
        self.open.lock().unwrap().remove(&tab);
    }

    fn shutdown(&self) {}
}

struct Handles {
    calls: Arc<Mutex<Vec<Call>>>,
    open: Arc<Mutex<BTreeSet<TabId>>>,
    /// The tab of each held Open, when it reaches the backend.
    entered: Receiver<TabId>,
    release: Sender<()>,
    /// One message per request of pane input that reached the backend.
    input_seen: Receiver<()>,
}

impl Handles {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn position(&self, wanted: impl Fn(&Call) -> bool) -> Option<usize> {
        self.calls().iter().position(wanted)
    }
}

fn backend(grace: Duration) -> (Launcher, Handles) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let open = Arc::new(Mutex::new(BTreeSet::new()));
    let (entered_tx, entered) = sync_channel(16);
    let (release, release_rx) = channel();
    let (input_tx, input_seen) = sync_channel(64);
    let handles = Handles {
        calls: Arc::clone(&calls),
        open: Arc::clone(&open),
        entered,
        release,
        input_seen,
    };
    let init = Mutex::new(Some(Recorder {
        calls,
        open,
        entered: entered_tx,
        release: Mutex::new(release_rx),
        input_seen: input_tx,
    }));
    let launcher = Launcher::PeerGrace(
        Box::new(move |control, frames| {
            let recorder = init.lock().unwrap().take().expect("one test generation");
            thread::spawn(move || {
                let _: ExitReason = serve_in_thread(
                    control,
                    frames,
                    ServeConfig::default(),
                    move |_ctx: BackendContext| Ok(recorder),
                )
                .join()
                .unwrap();
            })
        }),
        grace,
    );
    (launcher, handles)
}

/// Long enough that no request of these tests gives up by itself.
const PATIENT: Duration = Duration::from_secs(3600);

fn tab_count(owner: &LocalPreview) -> usize {
    owner.shared.state.lock().unwrap().tabs.len()
}

fn open_pane(owner: &LocalPreview, events: &Receiver<()>, html: &[u8]) -> Tab {
    let tab = owner.open(SCOPE, page(html)).ok().unwrap();
    ready(&tab, events);
    tab
}

fn snapshot_result(tab: &Tab, events: &Receiver<()>) -> Result<ActionResult, Error> {
    next(events, || match tab.take_result() {
        Some(result) => Some(result),
        None => match tab.status() {
            Status::Ended(error) => Some(Err(error)),
            _ => None,
        },
    })
}

// Given: an owner connected to a helper that answers
// When: a card snapshot is taken
// Then: the helper is asked for exactly the card values (Open 500 ms, 30 fps, 960x540 at scale
//       one; Capture 250 ms, once), the PNG reaches the caller only after the tab is closed,
//       and nothing is left open
#[test]
fn a_snapshot_asks_the_helper_for_the_card_values_and_closes_before_handing_over() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let snapshot = owner.open_snapshot(SCOPE, b"<p>card</p>".to_vec()).unwrap();
    let id = snapshot.id;
    let png = match snapshot_result(&snapshot, &events).unwrap() {
        ActionResult::Capture(png) => png,
        _ => panic!("a PNG"),
    };
    assert_eq!(&png[..4], b"\x89PNG");
    assert_eq!(
        helper.calls(),
        [
            Call::Open {
                tab: id,
                viewport: Viewport {
                    width: 960,
                    height: 540
                },
                frame_rate: 30,
                timeout_ms: 500,
                held: false,
            },
            Call::Capture {
                tab: id,
                timeout_ms: 250
            },
            Call::Close(id),
        ]
    );
    assert!(helper.open.lock().unwrap().is_empty());
    assert_eq!(tab_count(&owner), 0);
    owner.shutdown().join().unwrap();
}

// Given: three pane tabs and a snapshot whose Open is inside the helper
// When: a fourth pane Open is asked for
// Then: it is not refused as full; the snapshot's Capture is left unsent, its tab is closed,
//       the snapshot ends as set aside (not failed), and the Open is then sent
#[test]
fn an_open_waiting_for_the_fourth_place_sets_the_snapshot_aside_and_follows_its_close() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let panes: Vec<_> = (0..3)
        .map(|_| open_pane(&owner, &events, b"pane"))
        .collect();
    let snapshot = owner.open_snapshot(SCOPE, b"hold".to_vec()).unwrap();
    let held = helper.entered.recv().unwrap();
    assert_eq!(held, snapshot.id);

    let fourth = owner.open(SCOPE, page(b"fourth")).ok().unwrap();
    assert!(matches!(snapshot.status(), Status::Opening));
    helper.release.send(()).unwrap();

    ready(&fourth, &events);
    assert!(matches!(
        snapshot_result(&snapshot, &events),
        Err(Error::Superseded)
    ));
    let calls = helper.calls();
    let close = calls
        .iter()
        .position(|call| *call == Call::Close(snapshot.id))
        .expect("the snapshot tab is closed");
    let fourth_open = calls
        .iter()
        .position(|call| matches!(call, Call::Open { tab, .. } if *tab == fourth.id))
        .expect("the Open is sent");
    assert!(
        close < fourth_open,
        "the Open follows the confirmed close: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::Capture { .. })),
        "the unsent Capture is left out: {calls:?}"
    );
    assert_eq!(helper.open.lock().unwrap().len(), 4);
    drop(panes);
    owner.shutdown().join().unwrap();
}

// Given: all four places held by pane tabs
// When: a snapshot is asked for
// Then: it is refused without an Open reaching the helper (not a failure: the card stays
//       not taken)
#[test]
fn with_four_pane_tabs_no_snapshot_is_opened() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let _panes: Vec<_> = (0..MAX_TABS)
        .map(|_| open_pane(&owner, &events, b"pane"))
        .collect();
    assert!(matches!(
        owner.open_snapshot(SCOPE, b"<p>card</p>".to_vec()),
        Err(Error::Full)
    ));
    assert_eq!(
        helper
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::Open { .. }))
            .count(),
        MAX_TABS
    );
    owner.shutdown().join().unwrap();
}

// Given: a snapshot exists, and a pane Open waits
// When: another snapshot is asked for
// Then: neither is allowed: there is at most one snapshot, and none is started over a waiting
//       Open
#[test]
fn only_one_snapshot_exists_and_none_starts_over_a_waiting_open() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let snapshot = owner.open_snapshot(SCOPE, b"hold".to_vec()).unwrap();
    helper.entered.recv().unwrap();
    assert!(matches!(
        owner.open_snapshot(SCOPE, b"<p>two</p>".to_vec()),
        Err(Error::Busy)
    ));
    let first = owner.open(SCOPE, page(b"hold")).ok().unwrap();
    helper.release.send(()).unwrap();
    assert_eq!(helper.entered.recv().unwrap(), first.id);

    let second = owner.open(SCOPE, page(b"another")).ok().unwrap();
    assert!(
        !helper
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Open { tab, .. } if *tab == second.id)),
        "the second Open is waiting behind the held first Open"
    );
    assert!(matches!(
        owner.open_snapshot(SCOPE, b"<p>three</p>".to_vec()),
        Err(Error::Busy)
    ));

    helper.release.send(()).unwrap();
    ready(&first, &events);
    ready(&second, &events);
    assert!(matches!(
        snapshot_result(&snapshot, &events),
        Err(Error::Superseded)
    ));
    owner.shutdown().join().unwrap();
}

// Given: a snapshot has opened while pane input waits
// When: the worker takes its next step
// Then: the Capture is sent before that input, because only an Open (or an invalid scope) may
//       leave it unsent
#[test]
fn pane_input_does_not_hold_back_the_capture_of_an_opened_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let pane = open_pane(&owner, &events, b"pane");
    pane.set_visible(true);
    let snapshot = owner.open_snapshot(SCOPE, b"hold".to_vec()).unwrap();
    helper.entered.recv().unwrap();
    for x in [1., 2., 3.] {
        pane.input(Input::Move {
            x,
            y: 0.,
            buttons: 0,
        });
    }
    helper.release.send(()).unwrap();
    assert!(snapshot_result(&snapshot, &events).is_ok());
    // Input of the pane goes on afterwards: wait for its last move to reach the helper.
    helper.input_seen.recv().unwrap();
    let capture = helper
        .position(|call| matches!(call, Call::Capture { tab, .. } if *tab == snapshot.id))
        .expect("the Capture is sent");
    let first_input = helper
        .position(|call| matches!(call, Call::Cdp(_)))
        .expect("input goes on");
    assert!(capture < first_input, "{:?}", helper.calls());
    owner.shutdown().join().unwrap();
}

// Given: a snapshot whose Open does not answer in time (the client gives up) while the helper
//        goes on to open it late
// When: the client gives up
// Then: the place is not free until the snapshot's session is closed, the late success is
//       closed with it, and the pane tab is untouched
#[test]
fn an_open_the_client_gave_up_on_is_closed_even_if_the_helper_opens_it_late() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(Duration::from_secs(1));
    let (owner, events) = local_owner(dir.path(), launcher);
    let pane = open_pane(&owner, &events, b"pane");
    let snapshot = owner.open_snapshot(SCOPE, b"hold".to_vec()).unwrap();
    let id = helper.entered.recv().unwrap();
    assert_eq!(id, snapshot.id);

    // The wait ends by the client's own deadline: the snapshot failed, and the place is kept.
    let error = next(&events, || match snapshot.status() {
        Status::Ended(error) => Some(error),
        _ => None,
    });
    assert!(
        matches!(error, Error::Ipc(renderer_ipc::ClientError::Timeout)),
        "{error}"
    );
    assert_eq!(tab_count(&owner), 2, "the unconfirmed place is not free");
    assert!(matches!(
        owner.open_snapshot(SCOPE, b"<p>again</p>".to_vec()),
        Err(Error::Busy)
    ));

    // The helper opens the page after all; the close of the session still reaches it.
    helper.release.send(()).unwrap();
    next(&events, || (tab_count(&owner) == 1).then_some(()));
    assert!(
        helper
            .open
            .lock()
            .unwrap()
            .iter()
            .all(|tab| *tab == pane.id),
        "no tab of the snapshot is left: {:?}",
        helper.calls()
    );
    assert!(helper.calls().contains(&Call::Close(snapshot.id)));
    assert!(matches!(pane.status(), Status::Ready(_)));
    owner.shutdown().join().unwrap();
}

// Given: a generation whose helper ends while a snapshot is made
// When: the connection to the helper is lost
// Then: the snapshot ends as failed, with the reason, and the owner starts nothing else by
//       itself
#[test]
fn losing_the_helper_fails_the_snapshot_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let (owner, events) = local_owner(
        dir.path(),
        super::ipc::peer(|control, _frames| {
            let hello = super::ipc::request(&control).unwrap();
            super::ipc::answer_hello(&control, hello);
            let _ = super::ipc::answer_open(&control);
            // The helper dies before the Capture.
            drop(control);
        }),
    );
    let snapshot = owner.open_snapshot(SCOPE, b"<p>card</p>".to_vec()).unwrap();
    let result = snapshot_result(&snapshot, &events);
    assert!(
        matches!(result, Err(Error::Ipc(_))),
        "{:?}",
        result.map(|_| ())
    );
    // Nothing may start the helper again for a card; an explicit Open is what does.
    assert_eq!(owner.snapshot_room(SCOPE), SnapshotRoom::Lost);
    assert!(
        owner
            .open_snapshot(SCOPE, b"<p>again</p>".to_vec())
            .is_err()
    );
    owner.shutdown().join().unwrap();
}

// Given: the real helper (real CEF) and a page with a colour marker
// When: a card snapshot is taken, then a pane tab is opened
// Then: the picture carries the marker, nothing of the snapshot is left (no tab, no stream),
//       and the pane tab opens and streams
#[test]
#[ignore = "real CEF: build both renderer binaries and set EVORCH_GUI_TEST_RENDERER"]
fn cef_snapshot_shows_the_page_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let (owner, events) = local_owner(dir.path(), cef());
    let snapshot = owner
        .open_snapshot(SCOPE, b"<body style='background:#369'>".to_vec())
        .unwrap();
    let png = match snapshot_result(&snapshot, &events).unwrap() {
        ActionResult::Capture(png) => png,
        _ => panic!("a PNG"),
    };
    let picture = image::load_from_memory(&png).unwrap().to_rgba8();
    assert_eq!((picture.width(), picture.height()), (960, 540));
    assert_eq!(picture.get_pixel(480, 270).0, [0x33, 0x66, 0x99, 0xff]);
    assert_eq!(tab_count(&owner), 0);
    drop(snapshot);

    let pane = owner
        .open(SCOPE, page(b"<body style='background:#963'>"))
        .ok()
        .unwrap();
    ready(&pane, &events);
    pane.set_visible(true);
    let frame = next(&events, || pane.take_frame());
    let at = frame.bgra.len() / 2;
    assert_eq!(&frame.bgra[at..at + 4], &[0x33, 0x66, 0x99, 0xff]);
    owner.shutdown().join().unwrap();
}
