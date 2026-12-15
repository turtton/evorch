//! The helper side of the protocol: everything `evorch-renderer` does except
//! drive CEF.
//!
//! [`serve`] owns the two channels. One thread reads requests, validates them
//! and queues them for a single executor thread that calls the [`Backend`]
//! in arrival order; a writer thread sends responses and events; a sender
//! thread streams frames from the [`FrameQueue`] and waits for each
//! acknowledgement. Reading never waits for the backend, so `Shutdown` and a
//! closed channel are noticed while a slow request runs, and the backend is
//! told to stop.
//!
//! The helper never supervises or restarts anything: when the control channel
//! closes, or either channel breaks, it stops its backend and returns the
//! reason. The process that owns the helper decides what happens next.

use std::collections::HashMap;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::Value;

use crate::codec::{
    ACK_LIMITS, CONTROL_LIMITS, CodecError, FRAME_LIMITS, Kind, MAX_CONTROL_BODY, MAX_CONTROL_META,
    decode_meta, encode_meta, read_message, write_message,
};
use crate::frames::FrameQueue;
use crate::protocol::{
    Ack, ErrorKind, EventFrame, EventKind, FrameMeta, MAX_CLIPBOARD_BYTES, MAX_TABS,
    MAX_TIMEOUT_MS, Notices, OpenArtifact, Outcome, PROTOCOL_VERSION, RemoteError,
    RendererGeneration, Reply, Request, RequestFrame, RequestId, ResponseFrame, SessionId,
    SnapshotArtifact, TabGoneReason, TabId, Viewport,
};

/// Requests that may wait for the executor. A fuller queue answers `Busy`.
pub const MAX_QUEUED_REQUESTS: usize = 8;
const OUTBOX_DEPTH: usize = 256;

/// What a renderer implementation must do. Calls arrive from the executor
/// thread, one at a time, in request order; the tab table and every bound have
/// already been checked, so a backend only renders.
pub trait Backend: Send + Sync + 'static {
    /// Opens the page described by `open`; `files` are the bundle's
    /// `(path, mime, bytes)`. Returns the viewport actually in effect.
    fn open_artifact(
        &self,
        open: &OpenArtifact,
        files: Vec<(String, String, Vec<u8>)>,
    ) -> Result<Viewport, RemoteError>;
    fn resize(&self, tab: TabId, viewport: Viewport) -> Result<(), RemoteError>;
    /// Frame delivery for `tab` was switched; when enabled the backend should
    /// repaint so the first frame does not wait for the page to change.
    fn set_streaming(&self, tab: TabId, enabled: bool) -> Result<(), RemoteError>;
    /// Dynamic painting limit. Backends that cannot change it refuse explicitly.
    fn set_frame_rate(&self, _tab: TabId, _frame_rate: u8) -> Result<(), RemoteError> {
        Err(RemoteError::invalid("dynamic frame rate is unavailable"))
    }
    /// A PNG of the loaded page.
    fn capture(&self, tab: TabId, timeout: Duration) -> Result<Vec<u8>, RemoteError>;
    fn cdp(
        &self,
        tab: TabId,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RemoteError>;
    fn settle(&self, tab: TabId, timeout: Duration) -> Result<(), RemoteError>;
    fn take_notices(&self, tab: TabId) -> Result<Notices, RemoteError>;
    fn close_tab(&self, tab: TabId);
    /// Starts a card snapshot and returns at once; it is the one call that does not finish its
    /// work before it returns, so the executor is free for the next request while the page
    /// loads. The backend loads the page without streaming, takes one PNG when the page has
    /// loaded and Chromium has rendered it, closes the page, and only then reports
    /// [`SnapshotOutcome::Png`] to `done`. A failure at any point, including one in this call,
    /// is reported to `done` as well: `done` is the only way the request is answered.
    ///
    /// There is no deadline to pass or to honour: the helper's own safety valve ends a
    /// snapshot that never finishes by calling [`Backend::cancel_snapshot`].
    fn snapshot_artifact(
        &self,
        _snapshot: &SnapshotArtifact,
        _files: Vec<(String, String, Vec<u8>)>,
        done: SnapshotDone,
    ) {
        done.complete(SnapshotOutcome::Failed(RemoteError::new(
            ErrorKind::Unsupported,
            "this renderer takes no card snapshots",
        )));
    }
    /// Ends the snapshot of `tab` and returns once its page is closed, wherever the snapshot
    /// is (creating, loading, capturing); `Ok` also when there is no such snapshot any more.
    /// A snapshot that is ended this way reports a failure to its `done`. Called from the
    /// executor (a close of the tab) and from the safety valve's thread, possibly at once.
    /// `Err` means the close could not be confirmed: the tab stays reserved and the close
    /// request that asked for it fails.
    fn cancel_snapshot(&self, _tab: TabId) -> Result<(), RemoteError> {
        Ok(())
    }
    /// Stops everything and wakes any call that is waiting, snapshots included: when this
    /// returns no snapshot is running. Called once, from the thread that called [`serve`],
    /// before the backend is dropped there.
    fn shutdown(&self);
}

/// How a card snapshot ended, as its backend tells the server.
pub enum SnapshotOutcome {
    /// The picture, taken from a page that has since been closed.
    Png(Vec<u8>),
    /// No picture: the page failed to load or to be captured, or the snapshot was cancelled.
    Failed(RemoteError),
    /// The page could not be confirmed closed. The request is answered with `error`, but the
    /// tab stays reserved until a close of it succeeds, so a tab slot is never handed out while
    /// its browser may still exist.
    CloseUnconfirmed(RemoteError),
}

/// What the server knows of one card snapshot in flight, and the one place where it ends:
/// whoever reports first (the backend, a close request, the safety valve, shutdown) decides the
/// outcome and later reports change nothing.
pub struct SnapshotWatch {
    id: RequestId,
    tab: TabId,
    finished: Mutex<bool>,
    changed: std::sync::Condvar,
    /// Set before the safety valve cancels the snapshot, so that its failure is told apart.
    expired: AtomicBool,
}

impl SnapshotWatch {
    /// Waits until the snapshot has ended, or at most `timeout`; whether it has ended.
    pub fn wait_finished(&self, timeout: Option<Duration>) -> bool {
        let finished = lock(&self.finished);
        match timeout {
            None => *self
                .changed
                .wait_while(finished, |finished| !*finished)
                .unwrap_or_else(|e| e.into_inner()),
            Some(timeout) => {
                *self
                    .changed
                    .wait_timeout_while(finished, timeout, |finished| !*finished)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
        }
    }
}

/// The safety valve of a card snapshot: what ends a snapshot whose page never finishes. A page
/// that loads forever gives the helper no event to wait for, so without it the one snapshot
/// place would stay taken. The product's valve is [`MAX_TIMEOUT_MS`] for the whole snapshot,
/// counted once from its start; a test injects one that fires at once.
#[doc(hidden)]
pub trait SnapshotValve: Send + Sync + 'static {
    /// Blocks until the snapshot has ended (`false`) or the valve fires (`true`).
    fn fires(&self, watch: &SnapshotWatch) -> bool;
}

struct HelperValve;

impl SnapshotValve for HelperValve {
    fn fires(&self, watch: &SnapshotWatch) -> bool {
        !watch.wait_finished(Some(Duration::from_millis(u64::from(MAX_TIMEOUT_MS))))
    }
}

/// The backend's handle on the answer of one card snapshot. Completing it answers the request
/// and frees the tab; dropping it unused answers with an internal error, so a request is never
/// left without an answer.
pub struct SnapshotDone {
    watch: Arc<SnapshotWatch>,
    shared: Arc<Shared>,
}

impl SnapshotDone {
    pub fn tab(&self) -> TabId {
        self.watch.tab
    }

    pub fn complete(self, outcome: SnapshotOutcome) {
        self.shared.finish_snapshot(&self.watch, outcome);
    }
}

impl Drop for SnapshotDone {
    fn drop(&mut self) {
        self.shared.finish_snapshot(
            &self.watch,
            SnapshotOutcome::Failed(RemoteError::internal(
                "the snapshot ended without an answer from the renderer",
            )),
        );
    }
}

/// Why [`serve`] returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// The core asked the helper to stop and was answered.
    ShutdownRequested,
    /// The core closed the control channel.
    PeerClosed,
    /// The first request never arrived in time, or was not a valid `Hello`.
    HandshakeFailed(String),
    /// The backend could not start; the core was told.
    InitFailed(String),
    /// A channel carried something the protocol forbids, or broke.
    ProtocolViolation(String),
    /// The core stopped acknowledging frames, or the frame channel broke.
    FrameChannelFailed(String),
}

#[derive(Clone, Copy, Debug)]
pub struct ServeConfig {
    /// How long the core has to send `Hello`. A core that connects and says nothing neither
    /// completes nor disconnects.
    pub hello_timeout: Duration,
    /// Bounds a write, and the remainder of a message once it has begun. A stalled peer sends no
    /// event; a card snapshot's page progress is not measured by this.
    pub io_timeout: Duration,
    /// How long the core may take to acknowledge a frame.
    pub ack_timeout: Duration,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(30),
            io_timeout: Duration::from_secs(10),
            ack_timeout: Duration::from_secs(10),
        }
    }
}

struct Outgoing {
    kind: Kind,
    meta: Vec<u8>,
    body: Vec<u8>,
    clipboard: bool,
}

struct Shared {
    generation: AtomicU64,
    tabs: Mutex<HashMap<TabId, SessionId>>,
    /// The card snapshot in flight, by its tab (a snapshot's tab is also in `tabs`). At most
    /// one: the helper's tab places are the pane tabs' first.
    snapshots: Mutex<HashMap<TabId, Arc<SnapshotWatch>>>,
    valve: Arc<dyn SnapshotValve>,
    valve_threads: Mutex<Vec<JoinHandle<()>>>,
    queue: Arc<FrameQueue>,
    out: Mutex<Option<SyncSender<Outgoing>>>,
    clipboard_in_flight: AtomicBool,
    exit: Mutex<Option<ExitReason>>,
    shutting_down: AtomicBool,
    control_abort: UnixStream,
    frames_abort: UnixStream,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn generation(&self) -> RendererGeneration {
        RendererGeneration(self.generation.load(Ordering::Acquire))
    }

    /// Records the first reason to stop and breaks both channels, which wakes
    /// every thread that is blocked on one of them.
    fn abort(&self, reason: ExitReason) {
        lock(&self.exit).get_or_insert(reason);
        self.queue.close();
        let _ = self.control_abort.shutdown(Shutdown::Both);
        let _ = self.frames_abort.shutdown(Shutdown::Both);
    }

    fn send(&self, kind: Kind, meta: Vec<u8>, body: Vec<u8>) {
        let result = match lock(&self.out).as_ref() {
            Some(out) => out.try_send(Outgoing {
                kind,
                meta,
                body,
                clipboard: false,
            }),
            None => return,
        };
        match result {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => self.abort(ExitReason::ProtocolViolation(
                "the core stopped reading the control channel".into(),
            )),
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    fn respond(&self, id: RequestId, result: Result<(Reply, Vec<u8>), RemoteError>) {
        let (outcome, body) = match result {
            Ok((reply, body)) => (Outcome::Ok { reply }, body),
            Err(error) => (Outcome::Err { error }, Vec::new()),
        };
        let build = |outcome, body: Vec<u8>| {
            let frame = ResponseFrame {
                generation: self.generation(),
                id,
                outcome,
            };
            encode_meta(&frame).map(|meta| (meta, body))
        };
        let (meta, body) = match build(outcome, body) {
            Ok((meta, body))
                if meta.len() <= MAX_CONTROL_META && body.len() <= MAX_CONTROL_BODY =>
            {
                (meta, body)
            }
            // What the backend produced does not fit the channel; say so
            // instead of sending something the core would reject.
            _ => {
                let error = RemoteError::new(
                    ErrorKind::TooLarge,
                    "the result does not fit in a control message",
                );
                match build(Outcome::Err { error }, Vec::new()) {
                    Ok(parts) => parts,
                    Err(_) => return,
                }
            }
        };
        self.send(Kind::Response, meta, body);
    }

    fn reserve_tab(&self, tab: TabId, session: SessionId) -> Result<(), RemoteError> {
        let mut tabs = lock(&self.tabs);
        if tabs.contains_key(&tab) {
            return Err(RemoteError::new(
                ErrorKind::Conflict,
                format!("tab {tab} already exists"),
            ));
        }
        if tabs.len() >= MAX_TABS {
            return Err(RemoteError::new(
                ErrorKind::Busy,
                format!("at most {MAX_TABS} tabs can be open"),
            ));
        }
        tabs.insert(tab, session);
        Ok(())
    }

    fn release_tab(&self, tab: TabId) {
        lock(&self.tabs).remove(&tab);
        self.queue.set_streaming(tab, false);
    }

    fn require_tab(&self, tab: TabId) -> Result<(), RemoteError> {
        if lock(&self.tabs).contains_key(&tab) {
            Ok(())
        } else {
            Err(RemoteError::not_found(format!("tab {tab} is not open")))
        }
    }

    /// A tab that a pane drives: not a card snapshot, which only a close or its answer ends.
    fn require_pane(&self, tab: TabId) -> Result<(), RemoteError> {
        self.require_tab(tab)?;
        if lock(&self.snapshots).contains_key(&tab) {
            return Err(RemoteError::invalid(format!(
                "tab {tab} is a card snapshot and takes no commands"
            )));
        }
        Ok(())
    }

    /// Registers the snapshot of `tab`, whose place `reserve_tab` has taken. One at a time.
    fn begin_snapshot(&self, id: RequestId, tab: TabId) -> Result<Arc<SnapshotWatch>, RemoteError> {
        let mut snapshots = lock(&self.snapshots);
        if !snapshots.is_empty() {
            return Err(RemoteError::new(
                ErrorKind::Busy,
                "another card snapshot is already in flight",
            ));
        }
        let watch = Arc::new(SnapshotWatch {
            id,
            tab,
            finished: Mutex::new(false),
            changed: std::sync::Condvar::new(),
            expired: AtomicBool::new(false),
        });
        snapshots.insert(tab, Arc::clone(&watch));
        Ok(watch)
    }

    fn snapshot_of(&self, tab: TabId) -> Option<Arc<SnapshotWatch>> {
        lock(&self.snapshots).get(&tab).cloned()
    }

    /// The one end of a snapshot. The first report wins; it answers the request and, unless the
    /// page may still exist, frees the tab before the answer can be read, so the next request
    /// of the core never meets a place that is about to be free.
    fn finish_snapshot(&self, watch: &SnapshotWatch, outcome: SnapshotOutcome) {
        {
            let mut finished = lock(&watch.finished);
            if *finished {
                return;
            }
            *finished = true;
        }
        watch.changed.notify_all();
        let result = match outcome {
            SnapshotOutcome::Png(png) => {
                self.release_snapshot(watch.tab);
                Ok((Reply::Png, png))
            }
            SnapshotOutcome::Failed(error) => {
                self.release_snapshot(watch.tab);
                Err(if watch.expired.load(Ordering::Acquire) {
                    RemoteError::new(
                        ErrorKind::Expired,
                        "the card snapshot did not finish within the helper's safety valve \
                         and was closed",
                    )
                } else {
                    error
                })
            }
            SnapshotOutcome::CloseUnconfirmed(error) => Err(error),
        };
        self.respond(watch.id, result);
    }

    fn release_snapshot(&self, tab: TabId) {
        lock(&self.snapshots).remove(&tab);
        self.release_tab(tab);
    }

    /// Starts the safety valve of one snapshot. Its thread holds the backend, so it is joined
    /// before [`serve`] returns (see [`Shared::end_snapshots`]): the backend must be dropped on
    /// the thread that made it.
    fn start_valve<B: Backend>(self: &Arc<Self>, backend: &Arc<B>, watch: Arc<SnapshotWatch>) {
        let shared = Arc::clone(self);
        let backend = Arc::clone(backend);
        let thread = std::thread::spawn(move || {
            if !shared.valve.fires(&watch) {
                return;
            }
            watch.expired.store(true, Ordering::Release);
            eprintln!(
                "evorch-renderer: card snapshot of tab {} did not finish within the safety valve; closing it",
                watch.tab
            );
            let outcome = match backend.cancel_snapshot(watch.tab) {
                Ok(()) => SnapshotOutcome::Failed(RemoteError::internal("the snapshot expired")),
                Err(error) => SnapshotOutcome::CloseUnconfirmed(error),
            };
            shared.finish_snapshot(&watch, outcome);
        });
        let mut threads = lock(&self.valve_threads);
        let (done, running): (Vec<_>, Vec<_>) =
            threads.drain(..).partition(|thread| thread.is_finished());
        for thread in done {
            let _ = thread.join();
        }
        *threads = running;
        threads.push(thread);
    }

    /// Ends every snapshot that is still unanswered and waits for the valves: after the
    /// backend has been told to shut down, nothing of a snapshot may outlive it.
    fn end_snapshots(&self) {
        let watches: Vec<_> = lock(&self.snapshots).values().cloned().collect();
        for watch in watches {
            self.finish_snapshot(
                &watch,
                SnapshotOutcome::Failed(RemoteError::new(
                    ErrorKind::ShuttingDown,
                    "the renderer is shutting down",
                )),
            );
        }
        let threads: Vec<_> = lock(&self.valve_threads).drain(..).collect();
        for thread in threads {
            let _ = thread.join();
        }
    }
}

/// Handed to the backend when it starts: where it publishes frames and
/// reports what happens to a page on its own.
pub struct BackendContext {
    pub frames: Arc<FrameQueue>,
    pub events: EventSink,
}

/// Lets a backend report unsolicited events to its owner.
#[derive(Clone)]
pub struct EventSink {
    shared: Arc<Shared>,
}

impl EventSink {
    /// Best-effort notification to a clipboard-enabled owner. A page must not
    /// fill the control outbox (which also carries replies and tab lifetimes).
    pub fn clipboard_copied(&self, tab: TabId, text: String) {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return;
        }
        let tabs = lock(&self.shared.tabs);
        if !tabs.contains_key(&tab) {
            return;
        }
        let frame = EventFrame {
            generation: self.shared.generation(),
            event: EventKind::ClipboardCopied { tab },
        };
        let Ok(meta) = encode_meta(&frame) else {
            return;
        };
        let out = lock(&self.shared.out);
        if let Some(out) = out.as_ref()
            && !self.shared.clipboard_in_flight.swap(true, Ordering::AcqRel)
            && out
                .try_send(Outgoing {
                    kind: Kind::Event,
                    meta,
                    body: text.into_bytes(),
                    clipboard: true,
                })
                .is_err()
        {
            self.shared
                .clipboard_in_flight
                .store(false, Ordering::Release);
        }
    }

    /// The tab is gone: forget it and tell the core.
    pub fn tab_gone(&self, tab: TabId, reason: TabGoneReason) {
        let known = lock(&self.shared.tabs).contains_key(&tab);
        self.shared.release_tab(tab);
        if !known {
            return;
        }
        let frame = EventFrame {
            generation: self.shared.generation(),
            event: EventKind::TabGone { tab, reason },
        };
        if let Ok(meta) = encode_meta(&frame) {
            self.shared.send(Kind::Event, meta, Vec::new());
        }
    }
}

struct Job {
    frame: RequestFrame,
    body: Vec<u8>,
}

/// Runs the helper side of one connection until it ends.
///
/// `init` starts the backend after a valid `Hello`; its error is sent to the
/// core as the `Hello` response. It and `Backend::shutdown` run on the
/// calling thread, which matters for CEF.
pub fn serve<B: Backend>(
    control: UnixStream,
    frames: UnixStream,
    config: ServeConfig,
    init: impl FnOnce(BackendContext) -> Result<B, RemoteError>,
) -> ExitReason {
    serve_with_valve(control, frames, config, Arc::new(HelperValve), init)
}

/// [`serve`] with the safety valve of card snapshots chosen by the caller: a test seam, so
/// that the valve's effect is checked without waiting for it.
#[doc(hidden)]
pub fn serve_with_valve<B: Backend>(
    control: UnixStream,
    frames: UnixStream,
    config: ServeConfig,
    valve: Arc<dyn SnapshotValve>,
    init: impl FnOnce(BackendContext) -> Result<B, RemoteError>,
) -> ExitReason {
    let (writer_stream, control_abort, frames_abort, frames_stream) = match (
        control.try_clone(),
        control.try_clone(),
        frames.try_clone(),
        frames.try_clone(),
    ) {
        (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
        _ => return ExitReason::ProtocolViolation("cannot duplicate the channels".into()),
    };
    let (out_tx, out_rx) = sync_channel(OUTBOX_DEPTH);
    let shared = Arc::new(Shared {
        generation: AtomicU64::new(0),
        tabs: Mutex::new(HashMap::new()),
        snapshots: Mutex::new(HashMap::new()),
        valve,
        valve_threads: Mutex::new(Vec::new()),
        queue: Arc::new(FrameQueue::default()),
        out: Mutex::new(Some(out_tx)),
        clipboard_in_flight: AtomicBool::new(false),
        exit: Mutex::new(None),
        shutting_down: AtomicBool::new(false),
        control_abort,
        frames_abort,
    });
    let writer = {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || write_loop(writer_stream, out_rx, &shared, config))
    };
    let (backend, reason) = run(&control, frames_stream, &shared, config, init);
    // Reached by every path: stop the senders, then wait for the writer to
    // flush what is queued (the shutdown answer, late responses).
    shared.queue.close();
    *lock(&shared.out) = None;
    let _ = writer.join();
    let _ = control.shutdown(Shutdown::Both);
    let _ = frames.shutdown(Shutdown::Both);
    drop(backend);
    lock(&shared.exit).take().unwrap_or(reason)
}

fn run<B: Backend>(
    control: &UnixStream,
    frames_stream: UnixStream,
    shared: &Arc<Shared>,
    config: ServeConfig,
    init: impl FnOnce(BackendContext) -> Result<B, RemoteError>,
) -> (Option<Arc<B>>, ExitReason) {
    // Handshake.
    let _ = control.set_read_timeout(Some(config.hello_timeout));
    let hello = match read_request(control, config) {
        Ok(job) => job,
        Err(CodecError::Timeout) => {
            return (None, ExitReason::HandshakeFailed("no Hello arrived".into()));
        }
        Err(CodecError::Closed) => return (None, ExitReason::PeerClosed),
        Err(error) => return (None, ExitReason::HandshakeFailed(error.to_string())),
    };
    let _ = control.set_read_timeout(None);
    shared
        .generation
        .store(hello.frame.generation.0, Ordering::Release);
    let checked = match &hello.frame.request {
        Request::Hello { .. } => hello.frame.request.validate(hello.body.len()),
        _ => Err(RemoteError::invalid("the first request must be Hello")),
    };
    if let Err(error) = checked {
        let reason = ExitReason::HandshakeFailed(error.message.clone());
        shared.respond(hello.frame.id, Err(error));
        return (None, reason);
    }
    let context = BackendContext {
        frames: Arc::clone(&shared.queue),
        events: EventSink {
            shared: Arc::clone(shared),
        },
    };
    let backend = match init(context) {
        Ok(backend) => Arc::new(backend),
        Err(error) => {
            let reason = ExitReason::InitFailed(error.message.clone());
            shared.respond(hello.frame.id, Err(error));
            return (None, reason);
        }
    };
    shared.respond(
        hello.frame.id,
        Ok((
            Reply::Hello {
                protocol: PROTOCOL_VERSION,
                helper: format!("evorch-renderer {}", env!("CARGO_PKG_VERSION")),
            },
            Vec::new(),
        )),
    );

    let sender = {
        let shared = Arc::clone(shared);
        std::thread::spawn(move || frame_loop(frames_stream, &shared, config))
    };
    let (job_tx, job_rx) = sync_channel::<Job>(MAX_QUEUED_REQUESTS);
    let executor = {
        let shared = Arc::clone(shared);
        let backend = Arc::clone(&backend);
        std::thread::spawn(move || execute_loop(&backend, &shared, job_rx))
    };

    let (reason, shutdown_id) = read_loop(control, shared, config, &job_tx);

    shared.shutting_down.store(true, Ordering::Release);
    // Wakes a call the executor is waiting in; queued jobs are then answered
    // with ShuttingDown without reaching the backend.
    backend.shutdown();
    drop(job_tx);
    let _ = executor.join();
    // A snapshot has been stopped by the backend by now; one that was not answered is, and the
    // valves that hold the backend end, so the backend is dropped on this thread alone.
    shared.end_snapshots();
    if let Some(id) = shutdown_id {
        // Answered after everything else, so it is the last message the core
        // reads; a response to an earlier request can never follow it.
        shared.respond(id, Ok((Reply::Done, Vec::new())));
    }
    shared.queue.close();
    // Only the read half: it wakes a sender that waits for an acknowledgement,
    // while a frame that is half written is still sent whole. Cutting the write
    // side here left the core with a truncated frame, which it could not tell
    // from damage. A core that stopped reading holds this up for at most the
    // write timeout.
    let _ = shared.frames_abort.shutdown(Shutdown::Read);
    let _ = sender.join();
    (Some(backend), reason)
}

fn read_request(control: &UnixStream, config: ServeConfig) -> Result<Job, CodecError> {
    let message = read_message(control, CONTROL_LIMITS, Vec::new(), config.io_timeout)?;
    if message.kind != Kind::Request {
        return Err(CodecError::Malformed(format!(
            "expected a request, got {:?}",
            message.kind
        )));
    }
    let frame: RequestFrame = decode_meta(&message.meta)?;
    Ok(Job {
        frame,
        body: message.body,
    })
}

fn read_loop(
    control: &UnixStream,
    shared: &Arc<Shared>,
    config: ServeConfig,
    jobs: &SyncSender<Job>,
) -> (ExitReason, Option<RequestId>) {
    loop {
        let job = match read_request(control, config) {
            Ok(job) => job,
            Err(error) => {
                // A reason recorded by `abort` (frame channel, outbox) wins
                // over the shutdown it caused on this channel.
                let reason = match error {
                    CodecError::Closed => ExitReason::PeerClosed,
                    other => ExitReason::ProtocolViolation(other.to_string()),
                };
                return (lock(&shared.exit).clone().unwrap_or(reason), None);
            }
        };
        let Job { frame, body } = job;
        let id = frame.id;
        if frame.generation != shared.generation() {
            shared.respond(
                id,
                Err(RemoteError::new(
                    ErrorKind::StaleGeneration,
                    format!(
                        "request is for generation {}, this helper is generation {}",
                        frame.generation,
                        shared.generation()
                    ),
                )),
            );
            continue;
        }
        if let Request::Hello { .. } = frame.request {
            shared.respond(id, Err(RemoteError::invalid("Hello was already received")));
            continue;
        }
        if let Err(error) = frame.request.validate(body.len()) {
            shared.respond(id, Err(error));
            continue;
        }
        if let Request::Shutdown = frame.request {
            return (ExitReason::ShutdownRequested, Some(id));
        }
        match jobs.try_send(Job { frame, body }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => shared.respond(
                id,
                Err(RemoteError::new(
                    ErrorKind::Busy,
                    format!("{MAX_QUEUED_REQUESTS} requests are already waiting"),
                )),
            ),
            Err(TrySendError::Disconnected(_)) => {
                let reason = lock(&shared.exit)
                    .clone()
                    .unwrap_or_else(|| ExitReason::ProtocolViolation("executor stopped".into()));
                return (reason, None);
            }
        }
    }
}

fn execute_loop<B: Backend>(backend: &Arc<B>, shared: &Arc<Shared>, jobs: Receiver<Job>) {
    for Job { frame, body } in jobs {
        let result = if shared.shutting_down.load(Ordering::Acquire) {
            Err(RemoteError::new(
                ErrorKind::ShuttingDown,
                "the renderer is shutting down",
            ))
        } else {
            execute(backend, shared, frame.id, frame.request, body)
        };
        // A card snapshot is answered later, by whoever ends it.
        if let Some(result) = result.transpose() {
            shared.respond(frame.id, result);
        }
    }
}

/// Closes one tab, a card snapshot's included, which is cancelled and confirmed closed first.
fn close_one<B: Backend>(backend: &B, shared: &Shared, tab: TabId) -> Result<(), RemoteError> {
    if let Some(watch) = shared.snapshot_of(tab) {
        backend.cancel_snapshot(tab)?;
        shared.finish_snapshot(
            &watch,
            SnapshotOutcome::Failed(RemoteError::not_found(format!(
                "the snapshot of tab {tab} was closed"
            ))),
        );
        shared.release_snapshot(tab);
    } else {
        backend.close_tab(tab);
        shared.release_tab(tab);
    }
    Ok(())
}

/// `Ok(None)`: the request is answered later (a card snapshot).
fn execute<B: Backend>(
    backend: &Arc<B>,
    shared: &Arc<Shared>,
    id: RequestId,
    request: Request,
    body: Vec<u8>,
) -> Result<Option<(Reply, Vec<u8>)>, RemoteError> {
    let Request::SnapshotArtifact(snapshot) = request else {
        return execute_now(&**backend, shared, request, body).map(Some);
    };
    shared.reserve_tab(snapshot.tab, snapshot.session)?;
    let watch = match shared.begin_snapshot(id, snapshot.tab) {
        Ok(watch) => watch,
        Err(error) => {
            shared.release_tab(snapshot.tab);
            return Err(error);
        }
    };
    let files = snapshot.split_body(&body);
    shared.start_valve(backend, Arc::clone(&watch));
    backend.snapshot_artifact(
        &snapshot,
        files,
        SnapshotDone {
            watch,
            shared: Arc::clone(shared),
        },
    );
    Ok(None)
}

fn execute_now<B: Backend>(
    backend: &B,
    shared: &Shared,
    request: Request,
    body: Vec<u8>,
) -> Result<(Reply, Vec<u8>), RemoteError> {
    let ms = |timeout_ms: u32| Duration::from_millis(u64::from(timeout_ms));
    let done = |result: Result<(), RemoteError>| result.map(|()| (Reply::Done, Vec::new()));
    match request {
        Request::OpenArtifact(open) => {
            shared.reserve_tab(open.tab, open.session)?;
            let files = open.split_body(&body);
            match backend.open_artifact(&open, files) {
                Ok(viewport) => Ok((
                    Reply::Opened {
                        tab: open.tab,
                        viewport,
                    },
                    Vec::new(),
                )),
                Err(error) => {
                    shared.release_tab(open.tab);
                    Err(error)
                }
            }
        }
        Request::Resize { tab, viewport } => {
            shared.require_pane(tab)?;
            done(backend.resize(tab, viewport))
        }
        Request::SetStreaming { tab, enabled } => {
            shared.require_pane(tab)?;
            // Enabled first so the repaint the backend forces is accepted.
            if enabled {
                shared.queue.set_streaming(tab, true);
            }
            let result = backend.set_streaming(tab, enabled);
            if !enabled || result.is_err() {
                shared.queue.set_streaming(tab, false);
            }
            done(result)
        }
        Request::SetFrameRate { tab, frame_rate } => {
            shared.require_pane(tab)?;
            done(backend.set_frame_rate(tab, frame_rate))
        }
        Request::Capture { tab, timeout_ms } => {
            shared.require_pane(tab)?;
            backend
                .capture(tab, ms(timeout_ms))
                .map(|png| (Reply::Png, png))
        }
        Request::Cdp {
            tab,
            method,
            params,
            timeout_ms,
        } => {
            shared.require_pane(tab)?;
            backend
                .cdp(tab, &method, params, ms(timeout_ms))
                .map(|result| (Reply::Cdp { result }, Vec::new()))
        }
        Request::Settle { tab, timeout_ms } => {
            shared.require_pane(tab)?;
            done(backend.settle(tab, ms(timeout_ms)))
        }
        Request::TakeNotices { tab } => {
            shared.require_pane(tab)?;
            backend
                .take_notices(tab)
                .map(|notices| (Reply::Notices(notices.bounded()), Vec::new()))
        }
        Request::CloseTab { tab } => {
            shared.require_tab(tab)?;
            close_one(backend, shared, tab)?;
            Ok((Reply::Done, Vec::new()))
        }
        Request::CloseSession { session } => {
            let tabs: Vec<TabId> = lock(&shared.tabs)
                .iter()
                .filter(|(_, owner)| **owner == session)
                .map(|(tab, _)| *tab)
                .collect();
            // Every tab is tried; the first close that could not be confirmed is the answer.
            let mut unconfirmed = None;
            for tab in tabs {
                if let Err(error) = close_one(backend, shared, tab) {
                    unconfirmed.get_or_insert(error);
                }
            }
            match unconfirmed {
                Some(error) => Err(error),
                None => Ok((Reply::Done, Vec::new())),
            }
        }
        // Both are answered before a request reaches the executor; a snapshot is started by
        // `execute`.
        Request::Hello { .. } | Request::Shutdown | Request::SnapshotArtifact(_) => {
            Err(RemoteError::internal("request reached the executor twice"))
        }
    }
}

fn write_loop(
    stream: UnixStream,
    outgoing: Receiver<Outgoing>,
    shared: &Shared,
    config: ServeConfig,
) {
    let _ = stream.set_write_timeout(Some(config.io_timeout));
    for Outgoing {
        kind,
        meta,
        body,
        clipboard,
    } in outgoing.iter()
    {
        if let Err(error) = write_message(&stream, kind, &meta, &body, CONTROL_LIMITS) {
            shared.abort(ExitReason::ProtocolViolation(format!(
                "cannot write to the control channel: {error}"
            )));
            // Keep draining so senders never block on a dead writer.
            for _ in outgoing.iter() {}
            return;
        }
        if clipboard {
            shared.clipboard_in_flight.store(false, Ordering::Release);
        }
    }
}

fn frame_loop(stream: UnixStream, shared: &Shared, config: ServeConfig) {
    let _ = stream.set_write_timeout(Some(config.io_timeout));
    let _ = stream.set_read_timeout(Some(config.ack_timeout));
    let mut ack_buffer = Vec::new();
    while let Some(frame) = shared.queue.next() {
        let meta = FrameMeta {
            generation: shared.generation(),
            tab: frame.tab,
            seq: frame.seq,
            width: frame.width,
            height: frame.height,
        };
        let fail = |what: &str, detail: String| {
            // An orderly stop closes this channel itself to wake the sender; that
            // is not a failure and must not replace the stop reason or break the
            // control channel the shutdown answer is still leaving through.
            if shared.shutting_down.load(Ordering::Acquire) {
                return;
            }
            shared.abort(ExitReason::FrameChannelFailed(format!("{what}: {detail}")));
        };
        let Ok(meta_bytes) = encode_meta(&meta) else {
            return fail("encode", "frame meta".into());
        };
        if let Err(error) =
            write_message(&stream, Kind::Frame, &meta_bytes, &frame.bgra, FRAME_LIMITS)
        {
            return fail("send", error.to_string());
        }
        let ack = match read_message(&stream, ACK_LIMITS, ack_buffer, config.io_timeout) {
            Ok(ack) => ack,
            Err(error) => return fail("acknowledgement", error.to_string()),
        };
        ack_buffer = ack.body;
        match decode_meta::<Ack>(&ack.meta) {
            Ok(Ack { seq }) if ack.kind == Kind::Ack && seq == frame.seq => {}
            _ => {
                return fail(
                    "acknowledgement",
                    format!("unexpected reply to frame {}", frame.seq),
                );
            }
        }
        shared.queue.recycle(frame.bgra);
    }
}

/// Starts [`serve`] on its own thread; for tests and embedders that do not
/// need CEF's same-thread rule.
pub fn serve_in_thread<B: Backend>(
    control: UnixStream,
    frames: UnixStream,
    config: ServeConfig,
    init: impl FnOnce(BackendContext) -> Result<B, RemoteError> + Send + 'static,
) -> JoinHandle<ExitReason> {
    std::thread::spawn(move || serve(control, frames, config, init))
}
