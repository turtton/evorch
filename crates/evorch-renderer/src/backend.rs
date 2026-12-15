//! The CEF implementation of [`renderer_ipc::Backend`].
//!
//! Everything CEF- and egui-typed stays in here and in `browser-cef`; the
//! protocol only ever sees ids, bytes and plain data.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use browser_cef::offline::ArtifactBundle;
use browser_cef::{
    ArtifactPage, CardEnd, CardJob, CardStage, CefRuntime, PageSpec, RawFrame, RuntimeConfig,
};
use renderer_ipc::{
    Backend, BackendContext, ErrorKind, EventSink, FrameQueue, Notices, OpenArtifact, RemoteError,
    SnapshotArtifact, SnapshotDone, SnapshotOutcome, TabGoneReason, TabId, Viewport,
};
use serde_json::Value;

struct Tab {
    page: ArtifactPage,
    /// Set before the core's own close, so the watcher does not report it.
    close_requested: AtomicBool,
}

/// The card snapshot's page in the making, by its tab, and whether the backend still takes
/// one.
#[derive(Default)]
struct Cards {
    /// By tab, with the number of the job: a job that ends removes itself only if it is still the
    /// one registered, the tab being free again once its answer is given.
    jobs: HashMap<TabId, (u64, Arc<CardJob>)>,
    next_job: u64,
    shut_down: bool,
}

/// Set by a test that must know when a card's page has reached a stage: the helper then says so
/// on its standard error, which is not otherwise visible to the process that started it.
const REPORT_CARD_STAGES: &str = "EVORCH_RENDERER_REPORT_CARD_STAGES";

pub struct CefBackend {
    // Fields drop in order: every page is gone before the runtime shuts CEF
    // down, which must happen on the thread that created it.
    tabs: Arc<Mutex<HashMap<TabId, Arc<Tab>>>>,
    cards: Arc<Mutex<Cards>>,
    watchers: Mutex<Vec<JoinHandle<()>>>,
    frames: Arc<FrameQueue>,
    events: EventSink,
    forward_copies: bool,
    _runtime: CefRuntime,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Maps a `browser-cef` error string to a wire error.
fn remote(error: String) -> RemoteError {
    let timed_out = error.contains("timed out") || error.contains("did not");
    RemoteError::new(
        if timed_out {
            ErrorKind::Timeout
        } else {
            ErrorKind::Internal
        },
        error,
    )
}

impl CefBackend {
    /// Initializes CEF with the offline settings; must run on the thread that
    /// later drops the backend.
    pub fn start(
        ctx: BackendContext,
        config: RuntimeConfig,
        forward_copies: bool,
    ) -> Result<Self, RemoteError> {
        let runtime = CefRuntime::initialize(config).map_err(|error| {
            RemoteError::new(
                ErrorKind::Unavailable,
                format!("the browser engine did not start: {error}"),
            )
        })?;
        Ok(Self {
            tabs: Arc::default(),
            cards: Arc::default(),
            watchers: Mutex::default(),
            frames: ctx.frames,
            events: ctx.events,
            forward_copies,
            _runtime: runtime,
        })
    }

    fn tab(&self, tab: TabId) -> Result<Arc<Tab>, RemoteError> {
        lock(&self.tabs)
            .get(&tab)
            .cloned()
            .ok_or_else(|| RemoteError::not_found(format!("tab {tab} is not open")))
    }

    fn close(&self, tab: &Tab) {
        tab.close_requested.store(true, Ordering::Release);
        tab.page.close();
    }
}

impl Backend for CefBackend {
    fn open_artifact(
        &self,
        open: &OpenArtifact,
        files: Vec<(String, String, Vec<u8>)>,
    ) -> Result<Viewport, RemoteError> {
        let mut bundle = ArtifactBundle::default();
        for (path, mime, bytes) in files {
            bundle.insert(&path, &mime, bytes);
        }
        let spec = PageSpec {
            viewport: [open.viewport.width as i32, open.viewport.height as i32],
            frame_rate: i32::from(open.frame_rate),
        };
        let timeout = Duration::from_millis(u64::from(open.timeout_ms));
        let page = ArtifactPage::open(bundle, spec, timeout).map_err(remote)?;
        let id = open.tab;
        let frames = Arc::clone(&self.frames);
        page.set_raw_frame_sink(Some(move |frame: RawFrame<'_>| {
            frames.publish(id, frame.width as u32, frame.height as u32, frame.bgra);
        }));
        let tab = Arc::new(Tab {
            page,
            close_requested: AtomicBool::new(false),
        });
        lock(&self.tabs).insert(id, Arc::clone(&tab));
        let watcher = {
            let tabs = Arc::clone(&self.tabs);
            let events = self.events.clone();
            let forward_copies = self.forward_copies;
            std::thread::spawn(move || {
                let crashed = tab.page.watch(forward_copies.then_some(|text| {
                    if !tab.close_requested.load(Ordering::Acquire) {
                        events.clipboard_copied(id, text);
                    }
                }));
                if tab.close_requested.load(Ordering::Acquire) {
                    return;
                }
                lock(&tabs).remove(&id);
                events.tab_gone(
                    id,
                    if crashed {
                        TabGoneReason::Crashed
                    } else {
                        TabGoneReason::Closed
                    },
                );
            })
        };
        let mut watchers = lock(&self.watchers);
        // Join the watchers of tabs that are already gone, so repeated opens and
        // closes do not accumulate handles.
        let (done, running): (Vec<_>, Vec<_>) = watchers
            .drain(..)
            .partition(|watcher| watcher.is_finished());
        for watcher in done {
            let _ = watcher.join();
        }
        *watchers = running;
        watchers.push(watcher);
        Ok(open.viewport)
    }

    fn resize(&self, tab: TabId, viewport: Viewport) -> Result<(), RemoteError> {
        self.tab(tab)?
            .page
            .resize(viewport.width as i32, viewport.height as i32);
        Ok(())
    }

    fn set_streaming(&self, tab: TabId, enabled: bool) -> Result<(), RemoteError> {
        let tab = self.tab(tab)?;
        tab.page.set_streaming(enabled);
        if enabled {
            tab.page.request_repaint();
        }
        Ok(())
    }

    fn set_frame_rate(&self, tab: TabId, frame_rate: u8) -> Result<(), RemoteError> {
        self.tab(tab)?.page.set_frame_rate(frame_rate);
        Ok(())
    }

    fn capture(&self, tab: TabId, timeout: Duration) -> Result<Vec<u8>, RemoteError> {
        self.tab(tab)?.page.capture_png(timeout).map_err(remote)
    }

    fn cdp(
        &self,
        tab: TabId,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RemoteError> {
        self.tab(tab)?
            .page
            .call(method, params, timeout)
            .map_err(remote)
    }

    fn settle(&self, tab: TabId, timeout: Duration) -> Result<(), RemoteError> {
        self.tab(tab)?.page.settle(timeout).map_err(remote)
    }

    fn take_notices(&self, tab: TabId) -> Result<Notices, RemoteError> {
        let (blocked, dialogs) = self.tab(tab)?.page.take_notices();
        Ok(Notices { blocked, dialogs })
    }

    fn close_tab(&self, tab: TabId) {
        let removed = lock(&self.tabs).remove(&tab);
        if let Some(tab) = removed {
            self.close(&tab);
        }
    }

    fn snapshot_artifact(
        &self,
        snapshot: &SnapshotArtifact,
        files: Vec<(String, String, Vec<u8>)>,
        done: SnapshotDone,
    ) {
        let mut bundle = ArtifactBundle::default();
        for (path, mime, bytes) in files {
            bundle.insert(&path, &mime, bytes);
        }
        let spec = PageSpec {
            viewport: [
                snapshot.viewport.width as i32,
                snapshot.viewport.height as i32,
            ],
            frame_rate: i32::from(snapshot.frame_rate),
        };
        let tab = snapshot.tab;
        // Held until the job is registered: a job that ends at once must find itself there to
        // remove itself, not before.
        let mut cards = lock(&self.cards);
        if cards.shut_down {
            done.complete(SnapshotOutcome::Failed(RemoteError::new(
                ErrorKind::ShuttingDown,
                "the renderer is shutting down",
            )));
            return;
        }
        let registry = Arc::clone(&self.cards);
        cards.next_job += 1;
        let number = cards.next_job;
        let started = CardJob::start(bundle, spec, move |end| {
            let outcome = match end {
                CardEnd::Png(png) => SnapshotOutcome::Png(png),
                CardEnd::Failed(error) => SnapshotOutcome::Failed(remote(error)),
                // The job stays registered, so a close request meets it again.
                CardEnd::CloseUnconfirmed(error) => {
                    SnapshotOutcome::CloseUnconfirmed(RemoteError::internal(error))
                }
            };
            let unconfirmed = matches!(outcome, SnapshotOutcome::CloseUnconfirmed(_));
            // Answered first, removed after: a shutdown that finds the job registered waits for
            // its thread, so it cannot answer `Shutdown` ahead of this answer.
            done.complete(outcome);
            if !unconfirmed {
                let mut cards = lock(&registry);
                if cards.jobs.get(&tab).is_some_and(|(at, _)| *at == number) {
                    cards.jobs.remove(&tab);
                }
            }
        });
        match started {
            Ok(job) => {
                if std::env::var_os(REPORT_CARD_STAGES).is_some() {
                    let watched = Arc::clone(&job);
                    std::thread::spawn(move || {
                        if watched.wait_stage(CardStage::Loading) {
                            eprintln!("evorch-renderer: card snapshot of tab {tab} is loading");
                        }
                    });
                }
                cards.jobs.insert(tab, (number, job));
            }
            // `done` went with the closure and answers the request with an internal error.
            Err(error) => eprintln!("evorch-renderer: card snapshot thread: {error}"),
        }
    }

    fn cancel_snapshot(&self, tab: TabId) -> Result<(), RemoteError> {
        let job = lock(&self.cards)
            .jobs
            .get(&tab)
            .map(|(_, job)| Arc::clone(job));
        match job {
            Some(job) => job.cancel().map_err(RemoteError::internal),
            None => Ok(()),
        }
    }

    fn shutdown(&self) {
        let jobs: Vec<_> = {
            let mut cards = lock(&self.cards);
            cards.shut_down = true;
            cards
                .jobs
                .values()
                .map(|(_, job)| Arc::clone(job))
                .collect()
        };
        // Each job's page is closed (and its request answered) before the tabs go: nothing of a
        // snapshot is left running when the backend is dropped.
        for job in &jobs {
            let _ = job.cancel();
        }
        for job in &jobs {
            job.join();
        }
        let tabs: Vec<_> = lock(&self.tabs).drain().map(|(_, tab)| tab).collect();
        for tab in &tabs {
            self.close(tab);
        }
        // Each watcher returns once its page is closed.
        let watchers: Vec<_> = lock(&self.watchers).drain(..).collect();
        for watcher in watchers {
            let _ = watcher.join();
        }
    }
}
