//! GUI-owned offline renderer. The handle exchanges state with one executor;
//! it never binds, starts, calls into, or waits for the helper on the UI thread.
//! The Browser pane invalidates the scope on disconnect or selection change and
//! discards its own textures then (or when a tab becomes unavailable).

#[cfg(all(test, target_os = "linux"))]
pub(super) mod fake;
mod interrupt;
#[cfg(target_os = "linux")]
mod process;
#[cfg(windows)]
#[path = "local_preview/process_windows.rs"]
mod process;
#[cfg(target_os = "linux")]
mod profile;
#[cfg(all(test, target_os = "linux"))]
mod tests;

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use renderer_ipc::{
    BundleFile, ClientConfig, ClientError, EventKind, MAX_TABS, Notices, OpenArtifact,
    PendingSnapshot, ReceivedFrame, SnapshotArtifact, Viewport,
    ids::{RendererGeneration, SessionId, TabId},
    shared::FramePool,
};

use super::features::browser::{
    input::{Input, InputQueue},
    preview::InspectKind,
};
use interrupt::Interrupt;
use process::{Generation, Launcher};

const IDLE: Duration = Duration::from_secs(30);
// RendererClient offers nonblocking snapshots of each tab's latest frame and
// of channel state, but not a combined wait with the owner mailbox.
const OBSERVE: Duration = Duration::from_millis(16);
// While a tab is shown and streaming, frames are looked for this often: at the 16 ms of an idle
// helper the poll phase added a frame of delay to an input's reaction (a wheel step went from
// 17-34 ms to 33-65 ms in the measurement of docs/dev/renderer-measurement.md §11).
const FRAME_POLL: Duration = Duration::from_millis(4);
const CDP_TIMEOUT_MS: u32 = 5_000;

/// What a card snapshot asks of the helper: a small fixed page, no streaming, one picture. It
/// has no deadline here: the picture is ready when the page's load and Chromium's screenshot say
/// so, a card whose page does not finish is ended by the helper's safety valve, and an Open of a
/// pane ends it at once.
const SNAPSHOT_VIEWPORT: Viewport = Viewport {
    width: 960,
    height: 540,
};
const SNAPSHOT_FRAME_RATE: u8 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Scope {
    pub connection: u64,
    pub selection: u64,
}

pub(super) struct Open {
    /// Complete, verified bytes from the HTML reader, never the source view.
    pub html: Vec<u8>,
    pub viewport: Viewport,
    pub frame_rate: u8,
    /// How long the helper waits for a pane's page to load and paint. A card snapshot has no
    /// such wait (0, unused).
    pub timeout_ms: u32,
}

#[derive(Clone, Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("Offline preview unavailable: {0}")]
    Start(Arc<str>),
    #[error("Offline renderer cleanup could not be confirmed: {0}")]
    CleanupUnconfirmed(Arc<str>),
    #[error("Offline preview was cancelled")]
    Cancelled,
    #[error("All {MAX_TABS} offline preview tabs are in use")]
    Full,
    /// A card snapshot found the owner occupied by an explicit Open or another snapshot.
    #[error("The offline renderer is busy with an Open or another snapshot")]
    Busy,
    /// An explicit Open took the place of a card snapshot that had not been answered yet.
    #[error("The card snapshot gave way to an Open")]
    Superseded,
    #[error("The offline renderer tab ended: {0:?}")]
    Gone(renderer_ipc::TabGoneReason),
    #[error(transparent)]
    Ipc(#[from] ClientError),
}

impl Error {
    fn start(error: impl std::fmt::Display) -> Self {
        Self::Start(error.to_string().into())
    }
}

#[derive(Clone, Debug)]
pub(super) enum Status {
    Opening,
    Ready(Viewport),
    Ended(Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Capture { timeout_ms: u32 },
    Notices,
    Inspect(InspectKind),
}

pub(super) enum ActionResult {
    Capture(Vec<u8>),
    Notices(Notices),
    Inspect(InspectKind, serde_json::Value),
}

type Output = Arc<Mutex<TabOutput>>;

struct TabOutput {
    status: Status,
    frame: Option<Arc<ReceivedFrame>>,
    clipboard: Option<String>,
    action: ActionState,
}

enum ActionState {
    Empty,
    Queued(Action),
    InFlight,
    Done(Result<ActionResult, Error>),
}

/// Unique to one open, never a reusable slot index. Dropping it closes that
/// tab even when Open is still in flight.
pub(super) struct Tab {
    id: TabId,
    shared: Arc<Shared>,
    output: Output,
}

impl Tab {
    pub fn status(&self) -> Status {
        self.output.lock().unwrap().status.clone()
    }

    pub fn take_frame(&self) -> Option<Arc<ReceivedFrame>> {
        self.output.lock().unwrap().frame.take()
    }

    pub fn take_clipboard(&self) -> Option<String> {
        self.output.lock().unwrap().clipboard.take()
    }

    pub fn set_visible(&self, visible: bool) {
        self.update(|slot| {
            slot.visible = visible;
            if !visible {
                let mut output = slot.output.lock().unwrap();
                output.frame = None;
                output.clipboard = None;
            }
        });
    }

    pub fn resize(&self, viewport: Viewport) {
        self.update(|slot| slot.resize = Some(viewport));
    }

    /// This accepts translated input, not arbitrary DevTools commands. D must
    /// not translate host clipboard Paste into an Insert.
    pub fn input(&self, input: Input) {
        self.update(|slot| {
            if slot.opened && slot.visible {
                slot.inputs.push(input);
            }
        });
    }

    pub fn request(&self, action: Action) -> bool {
        let mut accepted = false;
        self.update(|slot| {
            let mut out = slot.output.lock().unwrap();
            if slot.opened && matches!(out.action, ActionState::Empty) {
                out.action = ActionState::Queued(action);
                accepted = true;
            }
        });
        accepted
    }

    pub fn take_result(&self) -> Option<Result<ActionResult, Error>> {
        let mut out = self.output.lock().unwrap();
        if matches!(out.action, ActionState::Done(_))
            && let ActionState::Done(result) =
                std::mem::replace(&mut out.action, ActionState::Empty)
        {
            return Some(result);
        }
        None
    }

    fn update(&self, f: impl FnOnce(&mut Slot)) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(slot) = state.tabs.get_mut(&self.id)
            && !slot.cancelled
        {
            f(slot);
            self.shared.changed.notify_one();
        }
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.update(Slot::cancel);
    }
}

pub(super) struct LocalPreview {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl LocalPreview {
    pub fn new(config_dir: PathBuf, wake: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        Self::start(
            config_dir,
            wake,
            Launcher::Installed,
            Some(PreviewOwnerLease::acquire()?),
        )
    }

    /// A window composed by an end-to-end test: the sealed bundle and renderer it names stand in
    /// for the installed ones. A product window uses [`Self::new`], which never reads a bundle
    /// from the environment.
    #[cfg(target_os = "linux")]
    pub fn from_bundle(
        config_dir: PathBuf,
        wake: impl Fn() + Send + 'static,
        bundle: &std::path::Path,
        executable: PathBuf,
    ) -> std::io::Result<Self> {
        let runtime = process_guard::GuardRuntime::from_bundle(bundle)?;
        Self::start(
            config_dir,
            wake,
            Launcher::Injected {
                runtime,
                executable,
            },
            Some(PreviewOwnerLease::acquire()?),
        )
    }

    fn start(
        config_dir: PathBuf,
        wake: impl Fn() + Send + 'static,
        launcher: Launcher,
        lease: Option<PreviewOwnerLease>,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker = thread::Builder::new()
            .name("gui-local-preview".into())
            .spawn({
                let shared = Arc::clone(&shared);
                move || {
                    thread::scope(|scope| {
                        struct StopRelay<'a>(&'a Interrupt);
                        impl Drop for StopRelay<'_> {
                            fn drop(&mut self) {
                                self.0.signal();
                            }
                        }
                        let _stop_relay = StopRelay(&shared.interrupt);
                        match thread::Builder::new()
                            .name("gui-preview-stop".into())
                            .spawn_scoped(scope, || shared.interrupt.relay())
                        {
                            Ok(_) => Worker::run(&shared, &wake, &config_dir, &launcher),
                            Err(error) => {
                                fail_all(&shared, Error::start(error), true);
                                wake();
                            }
                        }
                    });
                    if matches!(
                        shared.state.lock().unwrap().cleanup_error,
                        Some(Error::CleanupUnconfirmed(_))
                    ) && let Some(lease) = lease
                    {
                        // No second owner may replace a generation we could
                        // not prove reaped, even after this handle is dropped.
                        std::mem::forget(lease);
                    }
                }
            })?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Set to None on disconnect. Supply monotonically advancing epochs, not
    /// a conversation ID (A→B→A is three distinct scopes).
    pub fn set_scope(&self, scope: Option<Scope>) {
        let mut state = self.shared.state.lock().unwrap();
        if state.scope != scope {
            state.scope = scope;
            state.foreground = false;
            for slot in state.tabs.values_mut() {
                slot.cancel();
            }
            self.shared.changed.notify_one();
        }
    }

    /// Whether a pane Open has been accepted and its page is still on its way here: the UI says so
    /// the moment it accepts the Open, and says no once the page is handed over by `open` or the
    /// Open is given up. A card snapshot in the helper is set aside at once (closed, its late
    /// picture discarded) and none starts meanwhile. Changes state and wakes the worker; it waits
    /// for nothing.
    pub fn set_foreground(&self, scope: Scope, wanted: bool) {
        let mut state = self.shared.state.lock().unwrap();
        let wanted = wanted && !state.stopping && state.scope == Some(scope);
        if state.foreground == wanted {
            return;
        }
        state.foreground = wanted;
        if wanted {
            for slot in state.tabs.values_mut() {
                if slot.kind == SlotKind::Snapshot && !slot.cancelled {
                    slot.supersede();
                }
            }
        }
        self.shared.changed.notify_one();
    }

    pub fn open(&self, scope: Scope, open: Open) -> Result<Tab, Error> {
        let mut state = self.shared.state.lock().unwrap();
        if state.stopping || state.scope != Some(scope) {
            return Err(Error::Cancelled);
        }
        if let Some(error) = &state.cleanup_error {
            return Err(error.clone());
        }
        // A card snapshot in the fourth place is not a refusal: the Open waits for it to be
        // set aside and closed (see `State::next`).
        if state.panes() >= MAX_TABS {
            return Err(Error::Full);
        }
        Ok(self.insert(&mut state, SlotKind::Pane, open))
    }

    /// Whether a pane Open would be taken now, so that the window can wait with it instead of
    /// being refused. Only the UI thread adds places and the worker only frees them, so what
    /// this finds can only get better before [`Self::open`] is called.
    pub fn pane_room(&self, scope: Scope) -> PaneRoom {
        let state = self.shared.state.lock().unwrap();
        if state.stopping || state.scope != Some(scope) {
            return PaneRoom::Free;
        }
        let live = state
            .tabs
            .values()
            .filter(|slot| slot.kind == SlotKind::Pane && !slot.cancelled)
            .count();
        if live >= MAX_TABS {
            PaneRoom::Full
        } else if state.panes() >= MAX_TABS {
            PaneRoom::Closing
        } else {
            PaneRoom::Free
        }
    }

    /// Whether a card snapshot could start now, asked before the page is read so that a page
    /// is not read for nothing. `Wait` ends when a place is free again.
    pub fn snapshot_room(&self, scope: Scope) -> SnapshotRoom {
        let state = self.shared.state.lock().unwrap();
        if state.stopping || state.scope != Some(scope) {
            return SnapshotRoom::Wait;
        }
        if state.helper_lost || state.cleanup_error.is_some() {
            return SnapshotRoom::Lost;
        }
        let snapshot = state
            .tabs
            .values()
            .any(|slot| slot.kind == SlotKind::Snapshot);
        if snapshot || state.tabs.len() >= MAX_TABS || state.open_waiting() {
            SnapshotRoom::Wait
        } else {
            SnapshotRoom::Free
        }
    }

    /// A card snapshot: one request to the helper, which opens the page at a fixed size without
    /// streaming, captures it once the page has loaded and closes it; the worker closes the
    /// snapshot's session and then hands the PNG over. It never takes a place an Open could use:
    /// refused (`Full`, `Busy`) when all places are taken, when an Open waits, or when another
    /// snapshot exists. Refusal is not failure. An Open that arrives while the snapshot is in the
    /// helper ends it (`Superseded`) without waiting for the page.
    pub fn open_snapshot(&self, scope: Scope, html: Vec<u8>) -> Result<Tab, Error> {
        let mut state = self.shared.state.lock().unwrap();
        if state.stopping || state.scope != Some(scope) {
            return Err(Error::Cancelled);
        }
        if let Some(error) = &state.cleanup_error {
            return Err(error.clone());
        }
        if state.helper_lost {
            return Err(Error::Start(
                "the offline renderer ended unexpectedly".into(),
            ));
        }
        if state
            .tabs
            .values()
            .any(|slot| slot.kind == SlotKind::Snapshot)
        {
            return Err(Error::Busy);
        }
        if state.tabs.len() >= MAX_TABS {
            return Err(Error::Full);
        }
        if state.open_waiting() {
            return Err(Error::Busy);
        }
        let open = Open {
            html,
            viewport: SNAPSHOT_VIEWPORT,
            frame_rate: SNAPSHOT_FRAME_RATE,
            timeout_ms: 0,
        };
        Ok(self.insert(&mut state, SlotKind::Snapshot, open))
    }

    fn insert(&self, state: &mut State, kind: SlotKind, open: Open) -> Tab {
        state.last_tab += 1;
        let id = TabId(state.last_tab);
        let output = Arc::new(Mutex::new(TabOutput {
            status: Status::Opening,
            frame: None,
            clipboard: None,
            action: ActionState::Empty,
        }));
        state.tabs.insert(
            id,
            Slot {
                kind,
                output: Arc::clone(&output),
                open: Some(open),
                opened: false,
                cancelled: false,
                visible: false,
                streaming: false,
                disable_failed: false,
                resize: None,
                inputs: InputQueue::default(),
            },
        );
        self.shared.changed.notify_one();
        Tab {
            id,
            output,
            shared: Arc::clone(&self.shared),
        }
    }

    /// Signal immediately; the completion handle is for the caller outside
    /// the UI loop. If the GUI dies first, process-guard owns final cleanup.
    pub fn shutdown(mut self) -> JoinHandle<()> {
        self.stop();
        self.worker.take().expect("one worker")
    }

    fn stop(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.stopping = true;
        for slot in state.tabs.values_mut() {
            slot.cancel();
        }
        self.shared.interrupt.signal();
        self.shared.changed.notify_one();
    }
}

static OWNER_ACTIVE: AtomicBool = AtomicBool::new(false);

struct PreviewOwnerLease;

impl PreviewOwnerLease {
    fn acquire() -> std::io::Result<Self> {
        OWNER_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "GUI preview owner is already active",
                )
            })
    }
}

impl Drop for PreviewOwnerLease {
    fn drop(&mut self) {
        OWNER_ACTIVE.store(false, Ordering::Release);
    }
}

impl Drop for LocalPreview {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    interrupt: Arc<Interrupt>,
}

#[derive(Default)]
struct State {
    scope: Option<Scope>,
    last_tab: u64,
    tabs: BTreeMap<TabId, Slot>,
    stopping: bool,
    cleanup_error: Option<Error>,
    /// The helper ended without being asked to (it crashed, its connection or a close failed):
    /// no card snapshot starts a helper again until an explicit Open has.
    helper_lost: bool,
    /// The window has accepted a pane Open whose page it has not yet handed to [`LocalPreview::open`]
    /// (it is being read). Set from the UI thread, as a state change only: it sets a card snapshot
    /// aside and keeps another from starting, whatever the page read takes.
    foreground: bool,
    /// Closes a test left unconfirmed (see `fake`): the worker would be in the middle of them.
    #[cfg(test)]
    held_closes: std::collections::BTreeSet<TabId>,
}

/// What [`LocalPreview::snapshot_room`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SnapshotRoom {
    Free,
    /// Occupied for now: asked again when a place is free.
    Wait,
    /// The helper ended unasked: no snapshot starts one.
    Lost,
}

/// What [`LocalPreview::pane_room`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PaneRoom {
    Free,
    /// Every place is held by a tab that is being closed: the Open is sent once one is confirmed.
    Closing,
    /// Every place is held by a tab that stays open.
    Full,
}

/// A Browser pane tab, or the one card snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotKind {
    Pane,
    Snapshot,
}

struct Slot {
    kind: SlotKind,
    output: Output,
    open: Option<Open>,
    opened: bool,
    cancelled: bool,
    visible: bool,
    streaming: bool,
    disable_failed: bool,
    resize: Option<Viewport>,
    inputs: InputQueue,
}

impl Slot {
    /// Frames of this tab are wanted: shown, streaming, and not being closed.
    fn wanted(&self) -> bool {
        self.visible && self.streaming && !self.cancelled
    }

    fn cancel(&mut self) {
        self.cancelled = true;
        self.inputs.clear();
        self.end(Error::Cancelled);
    }

    /// A card snapshot gives way to an Open: the same as a cancellation, but the owner of the
    /// snapshot is told it was set aside, not abandoned.
    fn supersede(&mut self) {
        self.cancelled = true;
        self.inputs.clear();
        self.end(Error::Superseded);
    }

    fn end(&mut self, error: Error) {
        *self.output.lock().unwrap() = TabOutput {
            status: Status::Ended(error),
            frame: None,
            clipboard: None,
            action: ActionState::Empty,
        };
    }
}

enum Work {
    Open(Open),
    Close {
        submitted: bool,
    },
    Streaming(bool),
    Resize(Viewport),
    Action(Action),
    Input(Input),
    /// The card snapshot's one request. The worker does not wait for its picture: it goes on
    /// with the mailbox and takes the answer when the helper gives it.
    Snapshot(Open),
}

impl State {
    /// Places taken by Browser pane tabs (a slot being closed still counts until confirmed).
    fn panes(&self) -> usize {
        self.tabs
            .values()
            .filter(|slot| slot.kind == SlotKind::Pane)
            .count()
    }

    /// An explicit Open has asked and not been sent yet, or the window has accepted one and is
    /// still reading its page.
    fn open_waiting(&self) -> bool {
        self.foreground
            || self
                .tabs
                .values()
                .any(|slot| slot.kind == SlotKind::Pane && slot.open.is_some() && !slot.cancelled)
    }

    /// Places the helper holds or may hold: an Open sent (its answer lost or not), a tab open,
    /// or a close not yet confirmed.
    fn placed(&self) -> usize {
        self.tabs
            .values()
            .filter(|slot| slot.open.is_none())
            .count()
    }

    fn next(&mut self) -> Option<(TabId, Work)> {
        // CloseSession can wait for CEF to close the browser. Stop streaming
        // first, even if the close or a scope change is what hid the tab.
        if let Some((&id, _)) = self.tabs.iter().find(|(_, slot)| {
            slot.streaming && (!slot.visible || slot.cancelled) && !slot.disable_failed
        }) {
            return Some((id, Work::Streaming(false)));
        }
        if let Some((&id, slot)) = self.tabs.iter_mut().find(|(id, slot)| {
            slot.cancelled && {
                #[cfg(test)]
                {
                    !self.held_closes.contains(id)
                }
                #[cfg(not(test))]
                {
                    let _ = id;
                    true
                }
            }
        }) {
            return Some((
                id,
                Work::Close {
                    submitted: slot.open.take().is_none(),
                },
            ));
        }
        // An explicit Open goes before everything a card snapshot wants. A snapshot that is in the
        // helper is set aside whatever the page is doing, and gives up its place first (also the
        // fourth place, which Opens are not refused for): the Open is sent once that close is
        // confirmed, and never waits for the page to load or to be captured.
        if let Some(id) = self
            .tabs
            .iter()
            .find(|(_, slot)| slot.kind == SlotKind::Pane && slot.open.is_some())
            .map(|(&id, _)| id)
        {
            // A snapshot that was sent is closed at once, in the middle of whatever it waits for.
            if let Some(snapshot) = self.tabs.values_mut().find(|slot| {
                slot.kind == SlotKind::Snapshot && slot.open.is_none() && !slot.cancelled
            }) {
                snapshot.supersede();
                return self.next();
            }
            if self.placed() < MAX_TABS {
                let open = self.tabs.get_mut(&id).and_then(|slot| slot.open.take());
                return open.map(|open| (id, Work::Open(open)));
            }
        }
        if let Some((id, open)) = self.tabs.iter_mut().find_map(|(&id, slot)| {
            if slot.kind == SlotKind::Snapshot {
                slot.open.take().map(|open| (id, open))
            } else {
                None
            }
        }) {
            return Some((id, Work::Snapshot(open)));
        }
        self.tabs.iter_mut().find_map(|(&id, slot)| {
            if !slot.opened || slot.kind != SlotKind::Pane {
                return None;
            }
            #[cfg(test)]
            if self.held_closes.contains(&id) {
                return None;
            }
            let work = if slot.streaming != slot.visible {
                Work::Streaming(slot.visible)
            } else if let Some(viewport) = slot.resize.take() {
                Work::Resize(viewport)
            } else if let ActionState::Queued(action) = {
                let mut out = slot.output.lock().unwrap();
                match out.action {
                    ActionState::Queued(_) => {
                        std::mem::replace(&mut out.action, ActionState::InFlight)
                    }
                    _ => ActionState::Empty,
                }
            } {
                Work::Action(action)
            } else {
                Work::Input(slot.inputs.pop()?)
            };
            Some((id, work))
        })
    }
}

#[derive(Default)]
struct Worker {
    generation: Option<Generation>,
    serial: u64,
    pool: Option<Arc<FramePool>>,
    idle_until: Option<Instant>,
    /// The card snapshot that was sent and has not been answered, with the answer's place. At most
    /// one: a snapshot slot is unique.
    snapshot: Option<(TabId, PendingSnapshot)>,
}

impl Worker {
    fn run(shared: &Shared, wake: &dyn Fn(), config_dir: &std::path::Path, launcher: &Launcher) {
        let mut worker = Self::default();
        loop {
            if worker.observe(shared) {
                wake();
            }
            let mut state = shared.state.lock().unwrap();
            if state.stopping {
                drop(state);
                worker.retire(shared, None);
                return;
            }
            if let Some((tab, work)) = state.next() {
                worker.idle_until = None;
                drop(state);
                if worker.execute(shared, config_dir, launcher, tab, work) {
                    wake();
                }
                continue;
            }
            if worker.generation.is_some()
                && state.tabs.is_empty()
                && worker.idle_expired(Instant::now())
            {
                drop(state);
                worker.retire(shared, None);
                wake();
                continue;
            }
            if worker.generation.is_some() {
                let observe = if state.tabs.values().any(|slot| slot.wanted()) {
                    FRAME_POLL
                } else {
                    OBSERVE
                };
                let wait = worker.idle_until.map_or(observe, |until| {
                    observe.min(until.saturating_duration_since(Instant::now()))
                });
                drop(shared.changed.wait_timeout(state, wait).unwrap());
            } else {
                drop(shared.changed.wait(state).unwrap());
            }
        }
    }

    fn idle_expired(&mut self, now: Instant) -> bool {
        now >= *self.idle_until.get_or_insert(now + IDLE)
    }

    fn observe(&mut self, shared: &Shared) -> bool {
        let Some(generation) = &self.generation else {
            return false;
        };
        let client = generation.client();
        if let Some(reason) = client.closed() {
            self.retire(shared, Some(ClientError::Closed(reason).into()));
            return true;
        }
        // The helper answered the card: its session is closed, and then the picture is handed
        // over. A snapshot that was set aside meanwhile is closed by its own `Close` work.
        if let Some((tab, result)) = self
            .snapshot
            .as_ref()
            .and_then(|(tab, pending)| pending.try_take().map(|result| (*tab, result)))
        {
            self.snapshot = None;
            if is_live(shared, tab) {
                self.release_snapshot(shared, tab, result.map_err(Error::from));
            }
            return true;
        }
        let mut changed = false;
        let mut state = shared.state.lock().unwrap();
        while let Some(EventKind::TabGone { tab, reason }) = client.next_event(Some(Duration::ZERO))
        {
            if let Some(mut slot) = state.tabs.remove(&tab) {
                if !slot.cancelled {
                    slot.end(Error::Gone(reason));
                }
                changed = true;
            }
        }
        for (&id, slot) in &state.tabs {
            if let Some(frame) = client.wait_frame_for(id, Some(Duration::ZERO))
                && slot.visible
                && slot.streaming
                && !slot.cancelled
            {
                slot.output.lock().unwrap().frame = Some(frame);
                changed = true;
            }
        }
        changed
    }

    fn execute(
        &mut self,
        shared: &Shared,
        config_dir: &std::path::Path,
        launcher: &Launcher,
        tab: TabId,
        work: Work,
    ) -> bool {
        if let Work::Close { submitted: false } = work {
            finish_tab(shared, tab, Error::Cancelled);
            return true;
        }
        if matches!(work, Work::Open(_) | Work::Snapshot(_)) && self.generation.is_none() {
            self.serial += 1;
            let mut config = ClientConfig::new(RendererGeneration(self.serial));
            config.frame_pool = self
                .pool
                .get_or_insert_with(|| Arc::clone(&config.frame_pool))
                .clone();
            match launcher.start(config_dir, config, &shared.interrupt) {
                Ok(generation) => {
                    self.generation = Some(generation);
                    shared.state.lock().unwrap().helper_lost = false;
                }
                Err(error @ Error::CleanupUnconfirmed(_)) => {
                    fail_all(shared, error, true);
                    return true;
                }
                Err(error) => {
                    finish_tab(shared, tab, error);
                    return true;
                }
            }
        }
        let client = self
            .generation
            .as_ref()
            .expect("submitted work has a generation")
            .client();
        let session = SessionId(tab.0);
        let disabling = matches!(work, Work::Streaming(false));
        let enabling = matches!(work, Work::Streaming(true));
        let update = match work {
            Work::Open(open) => {
                // Avoid sending the body if scope changed during bind or Hello.
                if !is_live(shared, tab) {
                    finish_tab(shared, tab, Error::Cancelled);
                    return true;
                }
                let spec = OpenArtifact {
                    session,
                    tab,
                    viewport: open.viewport,
                    frame_rate: open.frame_rate,
                    timeout_ms: open.timeout_ms,
                    files: vec![BundleFile {
                        path: "index.html".into(),
                        mime: "text/html".into(),
                        len: open.html.len() as u64,
                    }],
                };
                client.open_artifact(spec, &open.html).map(Update::Opened)
            }
            Work::Close { .. } => {
                self.release(shared, tab, Error::Cancelled);
                return true;
            }
            Work::Snapshot(open) => {
                // The helper may have taken long to start, and an Open may have come meanwhile:
                // the page is not sent for a card that is already set aside.
                if !is_live(shared, tab) {
                    finish_tab(shared, tab, Error::Cancelled);
                    return true;
                }
                if shared.state.lock().unwrap().open_waiting() {
                    finish_tab(shared, tab, Error::Superseded);
                    return true;
                }
                let spec = SnapshotArtifact {
                    session,
                    tab,
                    viewport: open.viewport,
                    frame_rate: open.frame_rate,
                    files: vec![BundleFile {
                        path: "index.html".into(),
                        mime: "text/html".into(),
                        len: open.html.len() as u64,
                    }],
                };
                match client.snapshot_artifact(spec, &open.html) {
                    Ok(pending) => {
                        self.snapshot = Some((tab, pending));
                        if let Some(slot) = shared.state.lock().unwrap().tabs.get_mut(&tab) {
                            slot.opened = true;
                        }
                    }
                    Err(error) => fail_update(shared, tab, error.into(), false, false),
                }
                return true;
            }
            Work::Streaming(enabled) => client
                .set_streaming(tab, enabled)
                .map(|()| Update::Streaming(enabled)),
            Work::Resize(viewport) => client
                .resize(tab, viewport)
                .map(|()| Update::Resized(viewport)),
            Work::Action(action) => {
                let result = match action {
                    Action::Capture { timeout_ms } => client
                        .capture_png(tab, timeout_ms)
                        .map(ActionResult::Capture),
                    Action::Notices => client.take_notices(tab).map(ActionResult::Notices),
                    Action::Inspect(kind) => client
                        .cdp(tab, kind.method(), kind.params(), CDP_TIMEOUT_MS)
                        .map(|value| ActionResult::Inspect(kind, value)),
                };
                Ok(Update::Action(result.map_err(Error::from)))
            }
            Work::Input(Input::CopySelection) => match client.copy_selection(tab, CDP_TIMEOUT_MS) {
                Ok(text) if !text.is_empty() => Ok(Update::Clipboard(text)),
                Ok(_) => return false,
                Err(error) => {
                    tracing::debug!(%error, "GUI preview copy did not complete");
                    return false;
                }
            },
            Work::Input(input) => {
                if let Some((method, params)) = input.cdp()
                    && let Err(error) = client.cdp(tab, method, params, CDP_TIMEOUT_MS)
                {
                    // Never resend input whose effect cannot be known.
                    tracing::debug!(%error, "GUI preview input did not complete");
                }
                return false;
            }
        };
        match update {
            Ok(update) => commit_update(shared, tab, update),
            Err(error) => fail_update(shared, tab, error.into(), enabling, disabling),
        }
        true
    }

    fn release(&mut self, shared: &Shared, tab: TabId, error: Error) {
        if self
            .snapshot
            .as_ref()
            .is_some_and(|(snapshot, _)| *snapshot == tab)
        {
            self.snapshot = None;
        }
        let client = self.generation.as_ref().unwrap().client();
        // A client Timeout is not proof Open failed. Close this tab's private
        // session, ordered after Open even if it succeeds late. Hold the slot
        // until the close is acknowledged or the generation is retired.
        if let Err(close_error) = client.close_session(SessionId(tab.0)) {
            self.retire(shared, Some(close_error.into()));
        } else {
            finish_tab(shared, tab, error);
        }
    }

    /// The snapshot is over, with its PNG or why not: close its session first, so that the
    /// picture is handed over only once the tab is gone. A close that is not confirmed ends the
    /// generation, and with it the snapshot.
    fn release_snapshot(&mut self, shared: &Shared, tab: TabId, result: Result<Vec<u8>, Error>) {
        let client = self.generation.as_ref().unwrap().client();
        if let Err(close_error) = client.close_session(SessionId(tab.0)) {
            self.retire(shared, Some(close_error.into()));
        } else {
            finish_snapshot(shared, tab, result);
        }
    }

    fn retire(&mut self, shared: &Shared, cause: Option<Error>) {
        self.idle_until = None;
        self.snapshot = None;
        if cause.is_some() {
            shared.state.lock().unwrap().helper_lost = true;
        }
        if let Some(generation) = self.generation.take()
            && let Err(error) = generation.stop()
        {
            fail_all(shared, error, true);
        } else if let Some(error) = cause {
            fail_all(shared, error, false);
        }
    }
}

/// The helper did not confirm `work`: retire the tab. A disable that failed is not retried
/// and does not overtake another tab's pending disable. An enable whose answer was lost may
/// still have taken effect, so one disable is tried before the session is closed.
fn fail_update(shared: &Shared, tab: TabId, error: Error, enabling: bool, disabling: bool) {
    if let Some(slot) = shared.state.lock().unwrap().tabs.get_mut(&tab) {
        if !slot.cancelled {
            slot.end(error);
        }
        slot.cancelled = true;
        slot.disable_failed = disabling;
        if enabling {
            slot.streaming = true;
        }
    }
}

enum Update {
    Opened(Viewport),
    Resized(Viewport),
    Streaming(bool),
    Action(Result<ActionResult, Error>),
    Clipboard(String),
}

fn commit_update(shared: &Shared, tab: TabId, update: Update) {
    let mut state = shared.state.lock().unwrap();
    if let Some(slot) = state.tabs.get_mut(&tab) {
        let mut out = slot.output.lock().unwrap();
        match update {
            // A cancelled tab still needs to turn off a stream whose enable
            // was already in flight. No cancelled result reaches the UI.
            Update::Streaming(enabled) => slot.streaming = enabled,
            _ if slot.cancelled => {}
            Update::Opened(viewport) => {
                slot.opened = true;
                out.status = Status::Ready(viewport);
            }
            Update::Resized(viewport) => out.status = Status::Ready(viewport),
            Update::Action(result) => out.action = ActionState::Done(result),
            Update::Clipboard(text) => {
                if slot.wanted() {
                    out.clipboard = Some(text);
                }
            }
        }
    }
}

fn is_live(shared: &Shared, tab: TabId) -> bool {
    shared
        .state
        .lock()
        .unwrap()
        .tabs
        .get(&tab)
        .is_some_and(|slot| !slot.cancelled)
}

/// Removes the confirmed-closed snapshot slot and leaves its result for the owner of the handle,
/// unless that owner has already let go.
fn finish_snapshot(shared: &Shared, tab: TabId, result: Result<Vec<u8>, Error>) {
    let Some(slot) = shared.state.lock().unwrap().tabs.remove(&tab) else {
        return;
    };
    if slot.cancelled {
        return;
    }
    let mut out = slot.output.lock().unwrap();
    if let Err(error) = &result {
        out.status = Status::Ended(error.clone());
    }
    out.action = ActionState::Done(result.map(ActionResult::Capture));
}

fn finish_tab(shared: &Shared, tab: TabId, error: Error) {
    if let Some(mut slot) = shared.state.lock().unwrap().tabs.remove(&tab)
        && !slot.cancelled
    {
        slot.end(error);
    }
}

fn fail_all(shared: &Shared, error: Error, fatal: bool) {
    let mut state = shared.state.lock().unwrap();
    if fatal {
        state.cleanup_error = Some(error.clone());
    }
    for (_, mut slot) in std::mem::take(&mut state.tabs) {
        if !slot.cancelled {
            slot.end(error.clone());
        }
    }
}
