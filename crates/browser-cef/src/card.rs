//! One card snapshot of an offline artifact page, driven by the browser's own notices.
//!
//! A card shows a still picture of the page. Its page is created, loaded and captured by one
//! job on a thread of its own, so the thread that serves requests is free meanwhile and a
//! request that arrives (an Open of the pane) can end the job. The job waits for nothing but
//! events: the browser's creation notice, its load notice, the result callback of
//! `Page.captureScreenshot`, and its close notice. There is no deadline for the page: how long
//! it takes to load is not a failure, and a page that never loads is ended from outside, by
//! [`CardJob::cancel`] (the helper's safety valve, a close request, shutdown).
//!
//! The picture is the PNG Chromium returns for the loaded document, never an unrelated paint
//! callback, which can still be the initial white surface.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;

use crate::artifact::ArtifactContext;
use crate::browser::{CREATE_TIMED_OUT, CardLoad, Dialogs, OsrBrowser, Shared};
use crate::devtools::DevTools;
use crate::offline::{ArtifactBundle, INDEX};
use crate::page::PageSpec;

/// How a card job ended.
#[derive(Debug)]
pub enum CardEnd {
    /// The picture of the loaded page, taken before the page was closed.
    Png(Vec<u8>),
    /// No picture; the page is closed (or never existed).
    Failed(String),
    /// The page could not be confirmed closed.
    CloseUnconfirmed(String),
}

/// Where a card job is, in the order it passes through. A test that must cancel at a given step waits
/// for it with [`CardJob::wait_stage`], not for a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CardStage {
    /// Creating the browser.
    Creating,
    /// The browser exists; its document has not finished loading.
    Loading,
    /// Loaded; the screenshot is requested.
    Capturing,
    /// The page is being closed.
    Closing,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

const CANCELLED: &str = "the card snapshot was cancelled";

/// What a cancellation reaches: the browser's waiters and the capture that is under way.
#[derive(Default)]
struct Reach {
    browser: Option<Arc<Shared>>,
    devtools: Option<Arc<DevTools>>,
}

struct Control {
    cancelled: AtomicBool,
    reach: Mutex<Reach>,
    /// `Some(close confirmed)` once the job is over.
    ended: Mutex<Option<bool>>,
    ended_changed: Condvar,
    stage: Mutex<CardStage>,
    stage_changed: Condvar,
}

impl Control {
    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let (browser, devtools) = {
            let reach = lock(&self.reach);
            (reach.browser.clone(), reach.devtools.clone())
        };
        if let Some(browser) = browser {
            browser.notify();
        }
        // A capture that waits for its result is woken by failing it.
        if let Some(devtools) = devtools {
            devtools.detach();
        }
    }

    fn reach_browser(&self, browser: Arc<Shared>) {
        lock(&self.reach).browser = Some(browser);
    }

    fn reach_devtools(&self, devtools: Arc<DevTools>) {
        lock(&self.reach).devtools = Some(Arc::clone(&devtools));
        // A cancellation that came before this point found nothing to detach.
        if self.cancelled() {
            devtools.detach();
        }
    }

    fn end(&self, confirmed: bool) {
        *lock(&self.ended) = Some(confirmed);
        self.ended_changed.notify_all();
        // Whoever waits for a stage that was never reached is let go.
        self.stage_changed.notify_all();
    }

    fn set_stage(&self, stage: CardStage) {
        *lock(&self.stage) = stage;
        self.stage_changed.notify_all();
    }
}

/// A card's page in the making. Dropping it does not stop the job; [`CardJob::cancel`] does.
pub struct CardJob {
    control: Arc<Control>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl CardJob {
    /// Starts the job on its own thread and returns at once. `on_end` runs on that thread, once,
    /// after the page is closed (or could not be confirmed closed).
    pub fn start(
        bundle: ArtifactBundle,
        spec: PageSpec,
        on_end: impl FnOnce(CardEnd) + Send + 'static,
    ) -> std::io::Result<Arc<Self>> {
        Self::start_in(false, bundle, spec, on_end)
    }

    /// [`start`](Self::start) for a job that is already cancelled when its thread begins to create
    /// the page: the order a test needs, which a cancel that follows `start` cannot promise.
    #[doc(hidden)]
    pub fn start_cancelled(
        bundle: ArtifactBundle,
        spec: PageSpec,
        on_end: impl FnOnce(CardEnd) + Send + 'static,
    ) -> std::io::Result<Arc<Self>> {
        Self::start_in(true, bundle, spec, on_end)
    }

    fn start_in(
        cancelled: bool,
        bundle: ArtifactBundle,
        spec: PageSpec,
        on_end: impl FnOnce(CardEnd) + Send + 'static,
    ) -> std::io::Result<Arc<Self>> {
        let control = Arc::new(Control {
            cancelled: AtomicBool::new(cancelled),
            reach: Mutex::default(),
            ended: Mutex::new(None),
            ended_changed: Condvar::new(),
            stage: Mutex::new(CardStage::Creating),
            stage_changed: Condvar::new(),
        });
        let thread = {
            let control = Arc::clone(&control);
            std::thread::Builder::new()
                .name("card-snapshot".into())
                .spawn(move || {
                    let (end, confirmed) = run(&control, bundle, spec);
                    on_end(end);
                    control.end(confirmed);
                })?
        };
        Ok(Arc::new(Self {
            control,
            thread: Mutex::new(Some(thread)),
        }))
    }

    /// Ends the job and waits until its page is closed, whichever step it is in (creating,
    /// loading, capturing). `Err`: the close could not be confirmed. Safe to call from several
    /// threads and after the job has ended.
    pub fn cancel(&self) -> Result<(), String> {
        self.control.cancel();
        let ended = self
            .control
            .ended_changed
            .wait_while(lock(&self.control.ended), |ended| ended.is_none())
            .unwrap_or_else(|e| e.into_inner());
        match *ended {
            Some(false) => Err("the card snapshot's page could not be confirmed closed".into()),
            _ => Ok(()),
        }
    }

    /// Waits until the job has reached `stage` or ended; whether it reached it.
    pub fn wait_stage(&self, stage: CardStage) -> bool {
        let reached = self
            .control
            .stage_changed
            .wait_while(lock(&self.control.stage), |at| {
                *at < stage && lock(&self.control.ended).is_none()
            })
            .unwrap_or_else(|e| e.into_inner());
        *reached >= stage
    }

    /// Waits for the job's thread to return; call after [`cancel`](Self::cancel).
    pub fn join(&self) {
        if let Some(thread) = lock(&self.thread).take() {
            let _ = thread.join();
        }
    }
}

/// The whole job: create, wait for the load, capture, close. The second value is whether the
/// page is known to be closed.
fn run(control: &Control, bundle: ArtifactBundle, spec: PageSpec) -> (CardEnd, bool) {
    let created = ArtifactContext::create(bundle).and_then(|context| {
        OsrBrowser::create(
            context,
            &ArtifactContext::url(INDEX),
            spec.viewport,
            1.0,
            Dialogs::Suppress,
            spec.frame_rate,
        )
    });
    let browser = match created {
        Ok(browser) => browser,
        // CEF accepted the request but its notice did not come: the browser may still arrive (it
        // is closed on arrival), so the page is not known to be closed and the place is not
        // handed out.
        Err(error) if error == CREATE_TIMED_OUT => {
            return (CardEnd::CloseUnconfirmed(error), false);
        }
        // No browser was made.
        Err(error) => return (CardEnd::Failed(error), true),
    };
    control.reach_browser(Arc::clone(&browser.shared));
    control.set_stage(CardStage::Loading);
    let picture = capture(control, &browser);
    control.set_stage(CardStage::Closing);
    let confirmed = browser.close();
    let end = match (picture, confirmed) {
        (_, false) => CardEnd::CloseUnconfirmed(
            "the card snapshot's page could not be confirmed closed".into(),
        ),
        (Ok(png), true) => CardEnd::Png(png),
        (Err(error), true) => CardEnd::Failed(error),
    };
    (end, confirmed)
}

fn capture(control: &Control, browser: &OsrBrowser) -> Result<Vec<u8>, String> {
    if control.cancelled() {
        return Err(CANCELLED.into());
    }
    match browser.wait_card_loaded(|| control.cancelled()) {
        CardLoad::Loaded => {}
        CardLoad::Stopped => return Err(CANCELLED.into()),
        CardLoad::Closed => return Err("the page closed before it loaded".into()),
        CardLoad::Crashed(why) => return Err(format!("the page's renderer crashed: {why}")),
    }
    control.set_stage(CardStage::Capturing);
    let devtools = Arc::new(DevTools::attach(browser)?);
    control.reach_devtools(Arc::clone(&devtools));
    if control.cancelled() {
        return Err(CANCELLED.into());
    }
    // The result callback, or a detach (cancel, crash, close), ends this wait: the command has
    // no deadline of its own to expire.
    let shot = devtools.call(
        "Page.captureScreenshot",
        json!({
            "format": "png",
            "fromSurface": true,
            "captureBeyondViewport": false,
        }),
        Duration::MAX,
    );
    if control.cancelled() {
        return Err(CANCELLED.into());
    }
    let shot = shot?;
    let data = shot["data"].as_str().ok_or("the snapshot has no image")?;
    STANDARD.decode(data).map_err(|error| error.to_string())
}
