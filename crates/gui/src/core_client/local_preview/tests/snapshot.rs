//! The card snapshot against a real renderer server (`renderer_ipc::serve_in_thread`) whose
//! backend records what it is asked. A page that says `hold` never finishes loading: the test
//! never lets it, so every outcome below comes from the owner and the server, none from the page
//! finishing. Every wait is on a change the owner or the backend announces; no test reads a
//! clock.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::mpsc::{Receiver, SyncSender, sync_channel},
};

use renderer_ipc::{
    Backend, BackendContext, ExitReason, Notices, RemoteError, ServeConfig, SnapshotArtifact,
    SnapshotDone, SnapshotOutcome, serve_in_thread,
};

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Open {
        tab: TabId,
        viewport: Viewport,
        frame_rate: u8,
    },
    /// A card snapshot reached the backend.
    Snapshot {
        tab: TabId,
        viewport: Viewport,
        frame_rate: u8,
    },
    /// The page of a snapshot was closed; a picture is reported only after it.
    SnapshotPageClosed(TabId),
    /// The server asked the backend to end a snapshot.
    Cancel(TabId),
    Close(TabId),
    Cdp(TabId),
}

/// How a snapshot of a page that never loads ends once it is cancelled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnCancel {
    /// The page is closed and the snapshot reports failure.
    Fail,
    /// The page is closed, but the snapshot reports a picture after all, later, by the test.
    Late,
    /// The page cannot be confirmed closed.
    Stuck,
}

struct Recorder {
    calls: Arc<Mutex<Vec<Call>>>,
    open: Arc<Mutex<BTreeSet<TabId>>>,
    /// The tab of each snapshot that reached the backend and is loading.
    loading_tx: SyncSender<TabId>,
    /// Snapshots whose page is loading: only a cancel, or the end of the helper, ends them.
    loading: Mutex<BTreeMap<TabId, (SnapshotDone, OnCancel)>>,
    /// The `done` of a `Late` snapshot, handed to the test when it is cancelled.
    late: SyncSender<SnapshotDone>,
    input_seen: SyncSender<()>,
    /// An Open whose page says `gate` is announced here once it reaches the backend and is then
    /// held until the test releases it: the helper is busy with it, which nothing else can end.
    gate: Mutex<(SyncSender<TabId>, Receiver<()>)>,
}

const GATE: &[u8] = b"gate";
const HOLD: &[u8] = b"hold";
const LATE: &[u8] = b"late";
const STUCK: &[u8] = b"stuck";

fn says(page: &[u8], word: &[u8]) -> bool {
    page.windows(word.len()).any(|w| w == word)
}

impl Backend for Recorder {
    fn open_artifact(
        &self,
        open: &renderer_ipc::OpenArtifact,
        files: Vec<(String, String, Vec<u8>)>,
    ) -> Result<Viewport, RemoteError> {
        self.calls.lock().unwrap().push(Call::Open {
            tab: open.tab,
            viewport: open.viewport,
            frame_rate: open.frame_rate,
        });
        self.open.lock().unwrap().insert(open.tab);
        if says(&files[0].2, GATE) {
            let gate = self.gate.lock().unwrap();
            gate.0.send(open.tab).unwrap();
            gate.1.recv().unwrap();
        }
        Ok(open.viewport)
    }

    fn resize(&self, _tab: TabId, _viewport: Viewport) -> Result<(), RemoteError> {
        Ok(())
    }

    fn set_streaming(&self, _tab: TabId, _enabled: bool) -> Result<(), RemoteError> {
        Ok(())
    }

    fn capture(&self, _tab: TabId, _timeout: Duration) -> Result<Vec<u8>, RemoteError> {
        Ok(b"\x89PNG\r\n\x1a\nfake".to_vec())
    }

    fn snapshot_artifact(
        &self,
        snapshot: &SnapshotArtifact,
        files: Vec<(String, String, Vec<u8>)>,
        done: SnapshotDone,
    ) {
        let page = &files[0].2;
        self.calls.lock().unwrap().push(Call::Snapshot {
            tab: snapshot.tab,
            viewport: snapshot.viewport,
            frame_rate: snapshot.frame_rate,
        });
        if says(page, HOLD) {
            let on_cancel = if says(page, LATE) {
                OnCancel::Late
            } else if says(page, STUCK) {
                OnCancel::Stuck
            } else {
                OnCancel::Fail
            };
            self.loading
                .lock()
                .unwrap()
                .insert(snapshot.tab, (done, on_cancel));
            self.loading_tx.send(snapshot.tab).unwrap();
            return;
        }
        self.calls
            .lock()
            .unwrap()
            .push(Call::SnapshotPageClosed(snapshot.tab));
        done.complete(SnapshotOutcome::Png(b"\x89PNG\r\n\x1a\nfake".to_vec()));
    }

    fn cancel_snapshot(&self, tab: TabId) -> Result<(), RemoteError> {
        self.calls.lock().unwrap().push(Call::Cancel(tab));
        let mut loading = self.loading.lock().unwrap();
        let Some((done, on_cancel)) = loading.remove(&tab) else {
            return Ok(());
        };
        if on_cancel == OnCancel::Stuck {
            loading.insert(tab, (done, on_cancel));
            return Err(RemoteError::internal("the page did not close"));
        }
        self.calls
            .lock()
            .unwrap()
            .push(Call::SnapshotPageClosed(tab));
        match on_cancel {
            OnCancel::Late => self.late.send(done).unwrap(),
            _ => done.complete(SnapshotOutcome::Failed(RemoteError::internal("cancelled"))),
        }
        Ok(())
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

    fn shutdown(&self) {
        // Dropping a `done` answers its request, so no snapshot is left running.
        self.loading.lock().unwrap().clear();
    }
}

struct Handles {
    calls: Arc<Mutex<Vec<Call>>>,
    open: Arc<Mutex<BTreeSet<TabId>>>,
    /// The tab of each snapshot, once it is loading inside the backend.
    loading: Receiver<TabId>,
    late: Receiver<SnapshotDone>,
    /// One message per request of pane input that reached the backend.
    input_seen: Receiver<()>,
    /// The tab of each gated Open that reached the backend.
    entered: Receiver<TabId>,
    /// Lets the gated Open go.
    release: SyncSender<()>,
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
    let (loading_tx, loading) = sync_channel(16);
    let (late_tx, late) = sync_channel(16);
    let (input_tx, input_seen) = sync_channel(64);
    let (entered_tx, entered) = sync_channel(16);
    let (release, release_rx) = sync_channel(16);
    let handles = Handles {
        calls: Arc::clone(&calls),
        open: Arc::clone(&open),
        loading,
        late,
        input_seen,
        entered,
        release,
    };
    let init = Mutex::new(Some(Recorder {
        calls,
        open,
        loading_tx,
        loading: Mutex::new(BTreeMap::new()),
        late: late_tx,
        input_seen: input_tx,
        gate: Mutex::new((entered_tx, release_rx)),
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
// Then: the helper is asked once, for exactly the card values (30 fps, 960x540 at scale one),
//       its page is closed before the picture is reported, the PNG reaches the caller only
//       once the owner's tab is gone, and nothing is left open
#[test]
fn a_snapshot_asks_the_helper_for_the_card_values_and_hands_over_after_the_close() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let snapshot = owner.open_snapshot(SCOPE, b"<p>card</p>".to_vec()).unwrap();
    let id = snapshot.id;
    let png = next(&events, || match snapshot.take_result() {
        Some(result) => {
            assert_eq!(tab_count(&owner), 0, "handed over before the tab was gone");
            Some(result)
        }
        None => None,
    });
    let ActionResult::Capture(png) = png.unwrap() else {
        panic!("a PNG")
    };
    assert_eq!(&png[..4], b"\x89PNG");
    assert_eq!(
        helper.calls(),
        [
            Call::Snapshot {
                tab: id,
                viewport: Viewport {
                    width: 960,
                    height: 540
                },
                frame_rate: 30,
            },
            Call::SnapshotPageClosed(id),
        ]
    );
    assert!(helper.open.lock().unwrap().is_empty());
    owner.shutdown().join().unwrap();
}

// Given: a pane tab and a snapshot whose page never finishes loading
// When: the pane gets input
// Then: the helper serves the input while the snapshot is still loading: neither the owner nor
//       the helper waits for the card's page
#[test]
fn a_snapshot_that_is_loading_does_not_hold_back_pane_input() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let pane = open_pane(&owner, &events, b"pane");
    pane.set_visible(true);
    let snapshot = owner.open_snapshot(SCOPE, b"hold".to_vec()).unwrap();
    assert_eq!(helper.loading.recv().unwrap(), snapshot.id);
    for x in [1., 2., 3.] {
        pane.input(Input::Move {
            x,
            y: 0.,
            buttons: 0,
        });
    }
    helper.input_seen.recv().unwrap();
    assert!(
        helper
            .position(|call| matches!(call, Call::Cdp(_)))
            .is_some()
    );
    assert!(matches!(snapshot.status(), Status::Opening));
    assert!(snapshot.take_result().is_none());
    owner.shutdown().join().unwrap();
}

// Given: three pane tabs and a snapshot whose page never finishes loading (the test never lets
//        it load or be captured)
// When: a fourth pane Open is asked for
// Then: it is not refused as full; the snapshot is cancelled, its page is closed and it ends as
//       set aside (not failed); the Open is then sent, and the three panes live on
#[test]
fn an_open_waiting_for_the_fourth_place_sets_a_loading_snapshot_aside_and_follows_its_close() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let panes: Vec<_> = (0..3)
        .map(|_| open_pane(&owner, &events, b"pane"))
        .collect();
    let snapshot = owner.open_snapshot(SCOPE, b"hold".to_vec()).unwrap();
    assert_eq!(helper.loading.recv().unwrap(), snapshot.id);

    let fourth = owner.open(SCOPE, page(b"fourth")).ok().unwrap();
    ready(&fourth, &events);
    assert!(matches!(
        snapshot_result(&snapshot, &events),
        Err(Error::Superseded)
    ));
    let calls = helper.calls();
    let closed = calls
        .iter()
        .position(|call| *call == Call::SnapshotPageClosed(snapshot.id))
        .expect("the snapshot's page is closed");
    let fourth_open = calls
        .iter()
        .position(|call| matches!(call, Call::Open { tab, .. } if *tab == fourth.id))
        .expect("the Open is sent");
    assert!(
        closed < fourth_open,
        "the Open follows the confirmed close: {calls:?}"
    );
    assert_eq!(helper.open.lock().unwrap().len(), 4);
    assert!(
        panes
            .iter()
            .all(|pane| matches!(pane.status(), Status::Ready(_)))
    );
    owner.shutdown().join().unwrap();
}

// Given: all four places held by pane tabs
// When: a snapshot is asked for
// Then: it is refused without a request reaching the helper (not a failure: the card stays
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
            .filter(|call| matches!(call, Call::Snapshot { .. }))
            .count(),
        0
    );
    owner.shutdown().join().unwrap();
}

// Given: a loading snapshot, and a pane Open that the helper is busy with (held by the test)
// When: a second pane Open and another snapshot are asked for
// Then: the snapshot was closed before the first Open reached the helper; the second Open is
//       not sent while the first is held, and no snapshot starts over a waiting Open; once the
//       first is released both panes are ready and the card ended as set aside
#[test]
fn only_one_snapshot_exists_and_none_starts_over_a_waiting_open() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let snapshot = owner.open_snapshot(SCOPE, b"hold".to_vec()).unwrap();
    helper.loading.recv().unwrap();
    assert!(matches!(
        owner.open_snapshot(SCOPE, b"<p>two</p>".to_vec()),
        Err(Error::Busy)
    ));

    let first = owner.open(SCOPE, page(b"gate")).ok().unwrap();
    assert_eq!(helper.entered.recv().unwrap(), first.id);
    let closed = helper
        .position(|call| matches!(call, Call::SnapshotPageClosed(tab) if *tab == snapshot.id))
        .expect("the card's page was closed before the first Open reached the helper");
    let opened = helper
        .position(|call| matches!(call, Call::Open { tab, .. } if *tab == first.id))
        .unwrap();
    assert!(closed < opened);

    let second = owner.open(SCOPE, page(b"another")).ok().unwrap();
    assert!(
        !helper
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Open { tab, .. } if *tab == second.id)),
        "the second Open waits behind the first, which the helper still holds"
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

// Given: a snapshot whose page never finishes loading
// When: the window accepts a pane Open, whose page it has not yet handed over
// Then: the snapshot is cancelled and its page closed at once, before any Open reaches the
//       helper; it ends as set aside; no snapshot starts until the Open is over
#[test]
fn an_accepted_open_closes_a_loading_snapshot_before_its_page_is_handed_over() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let snapshot = owner.open_snapshot(SCOPE, b"hold".to_vec()).unwrap();
    assert_eq!(helper.loading.recv().unwrap(), snapshot.id);

    owner.set_foreground(SCOPE, true);
    assert!(matches!(
        snapshot_result(&snapshot, &events),
        Err(Error::Superseded)
    ));
    next(&events, || (tab_count(&owner) == 0).then_some(()));
    let calls = helper.calls();
    assert!(
        calls.contains(&Call::SnapshotPageClosed(snapshot.id)),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| matches!(call, Call::Open { .. })),
        "no Open was handed over: {calls:?}"
    );
    assert!(matches!(
        owner.open_snapshot(SCOPE, b"<p>again</p>".to_vec()),
        Err(Error::Busy)
    ));

    let pane = owner.open(SCOPE, page(b"pane")).ok().unwrap();
    owner.set_foreground(SCOPE, false);
    ready(&pane, &events);
    owner.shutdown().join().unwrap();
}

// Given: a snapshot that was cancelled by an Open, whose page reports a picture after all
// When: the late picture is reported
// Then: it is discarded: the snapshot stays set aside, no picture reaches the owner's handle,
//       and the helper goes on serving the pane
#[test]
fn a_picture_reported_after_the_snapshot_was_cancelled_is_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let snapshot = owner.open_snapshot(SCOPE, b"hold late".to_vec()).unwrap();
    helper.loading.recv().unwrap();
    let pane = owner.open(SCOPE, page(b"pane")).ok().unwrap();
    ready(&pane, &events);
    let done = helper.late.recv().unwrap();
    done.complete(SnapshotOutcome::Png(b"\x89PNG\r\n\x1a\nlate".to_vec()));
    assert!(matches!(
        snapshot_result(&snapshot, &events),
        Err(Error::Superseded)
    ));
    // The helper still answers after the late report.
    let another = open_pane(&owner, &events, b"another");
    assert!(matches!(another.status(), Status::Ready(_)));
    assert!(matches!(pane.status(), Status::Ready(_)));
    owner.shutdown().join().unwrap();
}

// Given: a snapshot whose page cannot be confirmed closed
// When: a pane Open sets it aside
// Then: no success is acknowledged: the generation is retired, the Open ends with an error
//       instead of being sent, and no snapshot is started again by itself
#[test]
fn a_snapshot_that_cannot_be_confirmed_closed_retires_the_generation() {
    let dir = tempfile::tempdir().unwrap();
    let (launcher, helper) = backend(PATIENT);
    let (owner, events) = local_owner(dir.path(), launcher);
    let snapshot = owner.open_snapshot(SCOPE, b"hold stuck".to_vec()).unwrap();
    helper.loading.recv().unwrap();
    let pane = owner.open(SCOPE, page(b"pane")).ok().unwrap();
    let ended = next(&events, || match pane.status() {
        Status::Ended(error) => Some(error),
        _ => None,
    });
    assert!(matches!(ended, Error::Ipc(_)), "{ended}");
    assert!(
        !helper
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Open { .. })),
        "the Open must not follow an unconfirmed close: {:?}",
        helper.calls()
    );
    assert!(matches!(snapshot.take_result(), None | Some(Err(_))));
    assert_eq!(owner.snapshot_room(SCOPE), SnapshotRoom::Lost);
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
            // The helper dies with the snapshot request in hand.
            let _ = super::ipc::request(&control);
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
