//! The card snapshot request: a one-shot picture whose answer is the backend's to give. The
//! backend here reports through channels the test owns, so every outcome below is ordered by a
//! message, not by a clock.
#![cfg(unix)]

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use renderer_ipc::*;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
use serde_json::Value;

const GENERATION: RendererGeneration = RendererGeneration(9);
const SESSION: SessionId = SessionId(5);
const PNG: &[u8] = b"\x89PNG card";

struct Cards {
    /// Snapshots that reached the backend and wait for the test to report.
    waiting: Mutex<HashMap<TabId, SnapshotDone>>,
    arrived: SyncSender<TabId>,
    /// One message when a snapshot is registered with the backend: a valve that fires waits for it,
    /// so its cancel finds the snapshot there.
    registered: SyncSender<()>,
    cancelled: SyncSender<TabId>,
    /// Whether `cancel_snapshot` can confirm the page closed.
    cancel_confirms: bool,
}

impl Backend for Cards {
    fn open_artifact(
        &self,
        open: &OpenArtifact,
        _files: Vec<(String, String, Vec<u8>)>,
    ) -> Result<Viewport, RemoteError> {
        Ok(open.viewport)
    }

    fn resize(&self, _: TabId, _: Viewport) -> Result<(), RemoteError> {
        Ok(())
    }

    fn set_streaming(&self, _: TabId, _: bool) -> Result<(), RemoteError> {
        Ok(())
    }

    fn capture(&self, _: TabId, _: Duration) -> Result<Vec<u8>, RemoteError> {
        Ok(PNG.to_vec())
    }

    fn cdp(&self, _: TabId, _: &str, params: Value, _: Duration) -> Result<Value, RemoteError> {
        Ok(params)
    }

    fn settle(&self, _: TabId, _: Duration) -> Result<(), RemoteError> {
        Ok(())
    }

    fn take_notices(&self, _: TabId) -> Result<Notices, RemoteError> {
        Ok(Notices::default())
    }

    fn close_tab(&self, _: TabId) {}

    fn snapshot_artifact(
        &self,
        snapshot: &SnapshotArtifact,
        _files: Vec<(String, String, Vec<u8>)>,
        done: SnapshotDone,
    ) {
        self.waiting.lock().unwrap().insert(snapshot.tab, done);
        let _ = self.registered.try_send(());
        self.arrived.send(snapshot.tab).unwrap();
    }

    fn cancel_snapshot(&self, tab: TabId) -> Result<(), RemoteError> {
        if !self.cancel_confirms {
            return Err(RemoteError::internal("the page did not close"));
        }
        if let Some(done) = self.waiting.lock().unwrap().remove(&tab) {
            done.complete(SnapshotOutcome::Failed(RemoteError::internal("cancelled")));
        }
        let _ = self.cancelled.try_send(tab);
        Ok(())
    }

    fn shutdown(&self) {
        self.waiting.lock().unwrap().clear();
    }
}

/// A valve that fires at once, or never: a snapshot is then ended by the valve or by its own end.
struct TestValve {
    fires: bool,
    registered: Mutex<Receiver<()>>,
}

impl SnapshotValve for TestValve {
    fn fires(&self, watch: &SnapshotWatch) -> bool {
        if self.fires {
            // The snapshot is registered with the backend before the valve fires.
            let _ = lock(&self.registered).recv();
            return true;
        }
        !watch.wait_finished(None)
    }
}

struct Rig {
    client: RendererClient,
    helper: std::thread::JoinHandle<ExitReason>,
    cards: Arc<Cards>,
    arrived: Receiver<TabId>,
    cancelled: Receiver<TabId>,
}

fn rig(cancel_confirms: bool) -> Rig {
    rig_with_valve(cancel_confirms, false)
}

fn rig_with_valve(cancel_confirms: bool, fires: bool) -> Rig {
    let (control_core, control_helper) = UnixStream::pair().unwrap();
    let (frames_core, frames_helper) = UnixStream::pair().unwrap();
    let (arrived_tx, arrived) = sync_channel(8);
    let (cancelled_tx, cancelled) = sync_channel(8);
    let (registered_tx, registered_rx) = sync_channel(8);
    let cards = Arc::new(Cards {
        waiting: Mutex::new(HashMap::new()),
        arrived: arrived_tx,
        registered: registered_tx,
        cancelled: cancelled_tx,
        cancel_confirms,
    });
    let backend = Arc::clone(&cards);
    let helper = std::thread::spawn(move || {
        serve_with_valve(
            control_helper,
            frames_helper,
            ServeConfig::default(),
            Arc::new(TestValve {
                fires,
                registered: Mutex::new(registered_rx),
            }),
            move |_| Ok(Shared(backend)),
        )
    });
    let (client, _) =
        RendererClient::connect(control_core, frames_core, ClientConfig::new(GENERATION)).unwrap();
    Rig {
        client,
        helper,
        cards,
        arrived,
        cancelled,
    }
}

/// `serve` owns its backend; the test keeps a handle to the same one.
struct Shared(Arc<Cards>);

impl Backend for Shared {
    fn open_artifact(
        &self,
        open: &OpenArtifact,
        files: Vec<(String, String, Vec<u8>)>,
    ) -> Result<Viewport, RemoteError> {
        self.0.open_artifact(open, files)
    }
    fn resize(&self, tab: TabId, viewport: Viewport) -> Result<(), RemoteError> {
        self.0.resize(tab, viewport)
    }
    fn set_streaming(&self, tab: TabId, enabled: bool) -> Result<(), RemoteError> {
        self.0.set_streaming(tab, enabled)
    }
    fn capture(&self, tab: TabId, timeout: Duration) -> Result<Vec<u8>, RemoteError> {
        self.0.capture(tab, timeout)
    }
    fn cdp(&self, tab: TabId, m: &str, p: Value, t: Duration) -> Result<Value, RemoteError> {
        self.0.cdp(tab, m, p, t)
    }
    fn settle(&self, tab: TabId, timeout: Duration) -> Result<(), RemoteError> {
        self.0.settle(tab, timeout)
    }
    fn take_notices(&self, tab: TabId) -> Result<Notices, RemoteError> {
        self.0.take_notices(tab)
    }
    fn close_tab(&self, tab: TabId) {
        self.0.close_tab(tab)
    }
    fn snapshot_artifact(
        &self,
        snapshot: &SnapshotArtifact,
        files: Vec<(String, String, Vec<u8>)>,
        done: SnapshotDone,
    ) {
        self.0.snapshot_artifact(snapshot, files, done)
    }
    fn cancel_snapshot(&self, tab: TabId) -> Result<(), RemoteError> {
        self.0.cancel_snapshot(tab)
    }
    fn shutdown(&self) {
        self.0.shutdown()
    }
}

fn card(tab: u64) -> (SnapshotArtifact, Vec<u8>) {
    let body = b"<p>card</p>".to_vec();
    (
        SnapshotArtifact {
            session: SESSION,
            tab: TabId(tab),
            viewport: Viewport {
                width: 960,
                height: 540,
            },
            frame_rate: 30,
            files: vec![BundleFile {
                path: "index.html".into(),
                mime: "text/html".into(),
                len: body.len() as u64,
            }],
        },
        body,
    )
}

const PANE: TabId = TabId(50);

/// A pane tab, for requests that are not the snapshot's.
fn open_pane(rig: &Rig) {
    let (open, body) = OpenArtifact::with_files(
        SessionId(6),
        PANE,
        Viewport {
            width: 8,
            height: 8,
        },
        30,
        1000,
        vec![("index.html".into(), "text/html".into(), b"x".to_vec())],
    );
    rig.client.open_artifact(open, &body).unwrap();
}

fn send(rig: &Rig, tab: u64) -> PendingSnapshot {
    let (snapshot, body) = card(tab);
    rig.client.snapshot_artifact(snapshot, &body).unwrap()
}

// Given: a card snapshot the backend has not reported on
// When: a later request is served, then the backend reports the picture
// Then: the executor was free for the later request (the snapshot did not hold it), no picture
//       existed before the report, and the one picture arrives after it; the tab is free again
#[test]
fn the_picture_comes_from_the_backend_report_and_the_executor_is_not_held() {
    let rig = rig(true);
    open_pane(&rig);
    let pending = send(&rig, 1);
    assert_eq!(rig.arrived.recv().unwrap(), TabId(1));
    // A request after the snapshot is answered while the snapshot is still unreported.
    rig.client.settle(PANE, 1000).unwrap();
    assert!(pending.try_take().is_none(), "no picture before the report");

    let done = rig.cards.waiting.lock().unwrap().remove(&TabId(1)).unwrap();
    done.complete(SnapshotOutcome::Png(PNG.to_vec()));
    assert_eq!(pending.wait().unwrap(), PNG);

    // The tab is free: a snapshot of it can be made again.
    let again = send(&rig, 1);
    assert_eq!(rig.arrived.recv().unwrap(), TabId(1));
    drop(again);
    rig.client.shutdown(Duration::from_secs(3600));
    rig.helper.join().unwrap();
}

// Given: a snapshot the backend reports on before anyone asks for the answer
// When: the answer is taken afterwards
// Then: it is not lost
#[test]
fn an_answer_that_comes_before_it_is_asked_for_is_kept() {
    let rig = rig(true);
    open_pane(&rig);
    let pending = send(&rig, 2);
    assert_eq!(rig.arrived.recv().unwrap(), TabId(2));
    let done = rig.cards.waiting.lock().unwrap().remove(&TabId(2)).unwrap();
    done.complete(SnapshotOutcome::Png(PNG.to_vec()));
    // A request behind the answer in the helper's outbox: when it returns, the answer is in.
    rig.client.settle(PANE, 1000).unwrap();
    assert_eq!(pending.try_take().unwrap().unwrap(), PNG);
    rig.client.shutdown(Duration::from_secs(3600));
    rig.helper.join().unwrap();
}

// Given: a second snapshot while one is in flight
// Then: it is refused as busy, and the first is untouched
#[test]
fn only_one_snapshot_is_in_flight() {
    let rig = rig(true);
    let first = send(&rig, 1);
    assert_eq!(rig.arrived.recv().unwrap(), TabId(1));
    let second = send(&rig, 2);
    match second.wait() {
        Err(ClientError::Remote(error)) => assert_eq!(error.kind, ErrorKind::Busy),
        other => panic!("{other:?}"),
    }
    assert!(first.try_take().is_none());
    rig.client.shutdown(Duration::from_secs(3600));
    rig.helper.join().unwrap();
}

// Given: a snapshot whose page never finishes
// When: its session is closed
// Then: the backend is asked to cancel it, the close is confirmed, the snapshot is answered as
//       cancelled (not as a picture), and a picture reported late changes nothing
#[test]
fn closing_the_session_cancels_the_snapshot_and_ends_it_once() {
    let rig = rig(true);
    let pending = send(&rig, 3);
    assert_eq!(rig.arrived.recv().unwrap(), TabId(3));
    rig.client.close_session(SESSION).unwrap();
    assert_eq!(rig.cancelled.recv().unwrap(), TabId(3));
    assert!(matches!(pending.wait(), Err(ClientError::Remote(_))));
    // The tab is free once the close is confirmed.
    let next = send(&rig, 3);
    assert_eq!(rig.arrived.recv().unwrap(), TabId(3));
    drop(next);
    rig.client.shutdown(Duration::from_secs(3600));
    rig.helper.join().unwrap();
}

// Given: a snapshot whose page cannot be confirmed closed
// When: its session is closed
// Then: the close is not acknowledged as done, and the tab stays reserved
#[test]
fn an_unconfirmed_close_is_not_acknowledged_and_keeps_the_tab() {
    let rig = rig(false);
    let pending = send(&rig, 4);
    assert_eq!(rig.arrived.recv().unwrap(), TabId(4));
    assert!(rig.client.close_session(SESSION).is_err());
    assert!(pending.try_take().is_none(), "no answer was made up");
    let (open, body) = OpenArtifact::with_files(
        SESSION,
        TabId(4),
        Viewport {
            width: 8,
            height: 8,
        },
        30,
        1000,
        vec![("index.html".into(), "text/html".into(), b"x".to_vec())],
    );
    assert!(
        rig.client.open_artifact(open, &body).is_err(),
        "the tab of a page that may still exist is not handed out"
    );
    rig.client.shutdown(Duration::from_secs(3600));
    rig.helper.join().unwrap();
}

// Given: a snapshot whose page never finishes, and a safety valve that fires
// When: the valve fires
// Then: the snapshot is cancelled, answered with the dedicated expiry error (not a load
//       failure), and a picture reported afterwards changes nothing
#[test]
fn the_safety_valve_ends_a_snapshot_with_its_own_error() {
    let rig = rig_with_valve(true, true);
    let pending = send(&rig, 5);
    match pending.wait() {
        Err(ClientError::Remote(error)) => assert_eq!(error.kind, ErrorKind::Expired),
        other => panic!("{other:?}"),
    }
    assert_eq!(rig.cancelled.recv().unwrap(), TabId(5));
    assert!(
        rig.cards.waiting.lock().unwrap().is_empty(),
        "the valve's cancel found the registered snapshot and ended it"
    );
    rig.client.shutdown(Duration::from_secs(3600));
    rig.helper.join().unwrap();
}

// Given: a snapshot in flight
// When: the helper is shut down
// Then: the snapshot is answered before the shutdown acknowledgement, so no waiter is left
#[test]
fn shutdown_answers_a_snapshot_in_flight() {
    let rig = rig(true);
    let pending = send(&rig, 6);
    assert_eq!(rig.arrived.recv().unwrap(), TabId(6));
    rig.client.shutdown(Duration::from_secs(3600));
    assert!(pending.try_take().is_some_and(|answer| answer.is_err()));
    assert_eq!(rig.helper.join().unwrap(), ExitReason::ShutdownRequested);
}
