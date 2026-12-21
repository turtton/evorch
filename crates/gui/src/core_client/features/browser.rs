//! Desktop feature of the `browser` area: the preview of an artifact in the renderer this
//! window owns, its input and what it reports.
//!
//! The page runs in a helper the window starts itself (`local_preview`), not in the core.
//! The core is asked for one thing only: the stored HTML of the artifact, read whole and
//! verified (`connection::html_artifact`). Everything after that, the page's frames, input,
//! resize, Capture, Notices and Inspect, goes between this feature and the local helper, so
//! the core's own renderer (the agents' tabs) is neither used nor held up by what a person
//! looks at. The agents' observation (`observation`) is the core's and unchanged.
//!
//! ## Flow
//!
//! `open_preview(ArtifactRef)` (from the artifacts feature or a conversation card) only
//! queues the reference. A later pass makes it a [`Preview`] and, one at a time, asks the
//! connection to read its page ([`FeatureContext::read_html`]). The verified bytes come back
//! through [`Feature::html_read`], and the next pass hands them to the local renderer, which
//! answers with a tab: `Opening`, then `Ready`, or why it cannot be shown.
//!
//! ## Rules
//!
//! * Receiving and everything slow is the owner's and the actor's (background); converting
//!   a BGRA frame and uploading the texture happen here, on the GUI thread, once per render.
//! * A page belongs to the connection and the conversation it was opened in. A disconnect or
//!   a change of the selection ends every preview and the read in flight; a late result of
//!   either is not shown.
//! * Input is the DevTools input methods the renderer allows. Moves, wheel steps and
//!   resizes are coalesced; the queues are bounded; a command whose outcome is unknown is
//!   not sent again. A paste is not forwarded (ADR 0034): the page never reads the host's
//!   clipboard.
//! * A tab that is not selected, whose area is not on screen, or whose window is minimized
//!   or collapsed is told it is hidden, which stops its frames at once.
//! * Without a renderer (no CEF, helper or bundle) the pane says why and shows the page's
//!   source, bounded. It never hands the page to the core's renderer, and to another program only
//!   when a person asks for it ([`external`]: "Open in default app").
mod clock;
#[cfg(any(unix, windows))]
mod external;
mod frame;
mod inline;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(in crate::core_client) mod input;
pub mod observation;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(in crate::core_client) mod preview;
mod snapshot;
mod view;

pub(in crate::core_client) use view::{page_has_focus, page_size_for};

// The tests drive the fake offline renderer, which exists only beside the Linux one.
#[cfg(all(test, target_os = "linux"))]
mod tests;

use std::{
    collections::VecDeque,
    mem,
    path::PathBuf,
    time::{Duration, Instant},
};

use super::{
    Availability, Feature, FeatureContext, FeatureId, FeatureReply, Visibility, data::DataNotice,
};
use crate::core_client::{
    connection::html_artifact::{HtmlReadError, HtmlReadKind, HtmlReadScope},
    local_preview::{
        self, Action as LocalAction, ActionResult, LocalPreview, Open, PaneRoom, Scope, Status,
    },
};
use clock::Clock;
use frame::{DecodeJob, Decoders, bgra_to_image};
use preview::{
    Action, Capture, Inspection, MAX_RESULT_BYTES, MAX_SOURCE_BYTES, Notices, Phase, Preview,
    PreviewId, Source, bounded, bounded_lines,
};
use renderer_ipc::{MAX_TABS, Viewport};
use workbench_protocol::{
    events::UiEvent,
    handshake::Capability,
    namespaces::{artifacts::ArtifactRef, browser::data::MAX_CAPTURE_BLOB_BYTES},
};

/// Previews open at once: the local renderer's tab limit.
const MAX_PREVIEWS: usize = MAX_TABS;
/// Artifacts waiting for a later render; the newest are kept.
const MAX_QUEUED: usize = 8;

/// Why a preview that was asked for in another session or conversation is not opened.
const LOST_STALE_OPEN: &str = "The connection or the conversation changed before this opened";
const LOST_CONNECTION: &str = "The connection to the core ended. Open it again.";
/// A preview opens at this size and is resized to its area afterwards.
const OPEN_VIEWPORT: Viewport = Viewport {
    width: 960,
    height: 640,
};
const MIN_VIEWPORT: u32 = 64;
/// At most one resize per tab in this interval.
const RESIZE_INTERVAL: Duration = Duration::from_millis(100);
/// A page is rendered at the rate and with the timeouts the core's renderer gave it.
const FRAME_RATE: u8 = 30;
const OPEN_TIMEOUT_MS: u32 = 30_000;
const CAPTURE_TIMEOUT_MS: u32 = 30_000;

/// What the screen asked for while drawing; applied in the drive step.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UiRequest {
    Close(PreviewId),
    Reopen(PreviewId),
    Do(PreviewId, Action),
}

/// The read of one page that the connection is making for this feature.
#[derive(Debug, Clone, Copy)]
struct Reading {
    target: ReadTarget,
    scope: HtmlReadScope,
}

/// What the page being read is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadTarget {
    /// A preview of this feature.
    Preview(PreviewId),
    /// The default app of the system ([`external`]).
    #[cfg(any(unix, windows))]
    External,
}

/// Called from the owner's threads when a frame or an answer is ready for the GUI thread.
pub type Wake = std::sync::Arc<dyn Fn() + Send + Sync>;

struct PreviewConfig {
    dir: PathBuf,
    wake: Wake,
    /// A sealed bundle and renderer a test composition names. Never read from the environment.
    #[cfg(target_os = "linux")]
    bundle: Option<(PathBuf, PathBuf)>,
}

enum Local {
    /// A window nobody gave a renderer to: every page falls back to its source.
    Unconfigured,
    /// Not started: the helper is bound and launched only when a page is opened.
    Configured(PreviewConfig),
    Running(LocalPreview),
}

pub struct BrowserFeature {
    observation: observation::ObservationFeature,
    clock: Clock,
    decoders: Decoders,
    queue: VecDeque<ArtifactRef>,
    previews: Vec<Preview>,
    selected: Option<PreviewId>,
    /// The one live page of the window, drawn by a card of the conversation. Its preview is in
    /// `previews` too (one reads, opens, shows and fails the same way) but is no tab of the pane.
    inline: Option<inline::Inline>,
    /// Counts the times the live page became another page or was enlarged, so a card can tell a
    /// note it kept about the page from one that is not about the page enlarged now.
    next_epoch: u64,
    next_preview: PreviewId,
    local: Local,
    snapshots: snapshot::Snapshots,
    /// Asks the window for another frame (a result of a background thread is ready).
    repaint: Option<Wake>,
    /// A session of the core is installed (between `reset` and `disconnected`).
    online: bool,
    /// Advance on a disconnect and on a change of the selection, so that what was started
    /// under an earlier one is never mistaken for the present (A→B→A is three scopes).
    connection: u64,
    selection: u64,
    reading: Option<Reading>,
    /// A page asked to be opened in the system's default app.
    #[cfg(any(unix, windows))]
    external: external::External,
    frames_shown: u64,
    results_taken: u64,
    next_read: u64,
    requests: Vec<UiRequest>,
    wake: Option<Instant>,
    notice: Option<String>,
}

impl Default for BrowserFeature {
    fn default() -> Self {
        Self::with_clock(Clock::system())
    }
}

fn merge_wake(wake: &mut Option<Instant>, at: Instant) {
    *wake = Some(wake.map_or(at, |w| w.min(at)));
}

/// Asks the tab for the size its area has now, at most once in [`RESIZE_INTERVAL`]. When that
/// has to wait, the time to ask again.
fn send_resize(p: &mut Preview, now: Instant) -> Option<Instant> {
    let want = p.want_viewport?;
    if Some(want) == p.resize_sent.or(p.viewport) {
        return None;
    }
    let tab = p.tab.as_ref()?;
    match p.last_resize {
        Some(last) if now.duration_since(last) < RESIZE_INTERVAL => Some(last + RESIZE_INTERVAL),
        _ => {
            p.last_resize = Some(now);
            p.resize_sent = Some(want);
            tab.resize(want);
            None
        }
    }
}

fn is_unavailable(error: &local_preview::Error) -> bool {
    matches!(
        error,
        local_preview::Error::Start(_) | local_preview::Error::CleanupUnconfirmed(_)
    )
}

impl BrowserFeature {
    fn with_clock(clock: Clock) -> Self {
        Self {
            observation: observation::ObservationFeature::with_clock(clock.clone()),
            clock,
            decoders: Decoders::default(),
            queue: VecDeque::new(),
            previews: Vec::new(),
            selected: None,
            inline: None,
            next_epoch: 0,
            next_preview: 0,
            local: Local::Unconfigured,
            snapshots: snapshot::Snapshots::default(),
            repaint: None,
            online: false,
            connection: 1,
            selection: 1,
            reading: None,
            #[cfg(any(unix, windows))]
            external: external::External::default(),
            frames_shown: 0,
            results_taken: 0,
            next_read: 0,
            requests: Vec::new(),
            wake: None,
            notice: None,
        }
    }

    /// The agents' observation, which the Subagents tab's panes read and ask through.
    pub(in crate::core_client) fn observation(&self) -> &observation::ObservationFeature {
        &self.observation
    }

    pub(in crate::core_client) fn observation_mut(
        &mut self,
    ) -> &mut observation::ObservationFeature {
        &mut self.observation
    }

    /// Gives the window its offline renderer. Nothing starts until a page is opened.
    pub fn configure_preview(&mut self, config_dir: PathBuf, wake: Wake) {
        self.repaint = Some(wake.clone());
        self.local = Local::Configured(PreviewConfig {
            dir: config_dir,
            wake,
            #[cfg(target_os = "linux")]
            bundle: None,
        });
    }

    /// A test composition's renderer: the sealed guard `bundle` and the `renderer` it may
    /// start. A product window uses [`Self::configure_preview`] and the bundle installed
    /// beside it.
    #[cfg(target_os = "linux")]
    pub fn configure_preview_with_bundle(
        &mut self,
        config_dir: PathBuf,
        wake: Wake,
        bundle: PathBuf,
        renderer: PathBuf,
    ) {
        self.repaint = Some(wake.clone());
        self.local = Local::Configured(PreviewConfig {
            dir: config_dir,
            wake,
            bundle: Some((bundle, renderer)),
        });
    }

    /// The window is leaving: signal the owner to stop at once, and hand back what ends it.
    pub fn shutdown_preview(&mut self) -> Option<std::thread::JoinHandle<()>> {
        self.previews.clear();
        self.inline = None;
        match mem::replace(&mut self.local, Local::Unconfigured) {
            Local::Running(local) => Some(local.shutdown()),
            _ => None,
        }
    }

    /// The page cards in view; the pictures of the newest are taken one at a time.
    pub fn want_snapshots(&mut self, shown: Vec<ArtifactRef>) -> bool {
        self.snapshots.want(shown)
    }

    /// How many frames of the local renderer were put on screen so far (an end-to-end test
    /// watches it advance).
    pub fn frames_shown(&self) -> u64 {
        self.frames_shown
    }

    /// How many answers of the local renderer to Capture, Notices and Inspect arrived so far (an
    /// end-to-end test waits for the next one after it asked).
    pub fn results_taken(&self) -> u64 {
        self.results_taken
    }

    /// How many previews have a picture on screen.
    pub fn pictures_shown(&self) -> usize {
        self.previews
            .iter()
            .filter(|p| p.picture.texture().is_some())
            .count()
    }

    fn scope(&self) -> Option<Scope> {
        self.online.then_some(Scope {
            connection: self.connection,
            selection: self.selection,
        })
    }

    fn sync_scope(&self) {
        if let Local::Running(local) = &self.local {
            local.set_scope(self.scope());
        }
    }

    /// Tells the owner, as a state change only, whether a pane Open has been accepted and its
    /// page has not reached it yet. From that moment a card snapshot in the helper is set aside
    /// and none starts: the Open does not wait for the page to be read to take precedence.
    fn sync_foreground(&self) {
        let wanted = self.previews.iter().any(|p| {
            matches!(
                p.phase,
                Phase::Waiting | Phase::Reading(_) | Phase::Starting
            )
        });
        if let (Local::Running(local), Some(scope)) = (&self.local, self.scope()) {
            local.set_foreground(scope, wanted);
        }
    }

    /// The owner, started on first use. A failure to start is the reason the page falls back
    /// to its source; the next page tries again.
    fn local(&mut self) -> Result<&LocalPreview, String> {
        if let Local::Configured(config) = &self.local {
            let wake = {
                let wake = config.wake.clone();
                move || wake()
            };
            #[cfg(target_os = "linux")]
            let made = match &config.bundle {
                Some((bundle, renderer)) => {
                    LocalPreview::from_bundle(config.dir.clone(), wake, bundle, renderer.clone())
                }
                None => LocalPreview::new(config.dir.clone(), wake),
            };
            #[cfg(not(target_os = "linux"))]
            let made = LocalPreview::new(config.dir.clone(), wake);
            match made {
                Ok(local) => {
                    local.set_scope(self.scope());
                    self.local = Local::Running(local);
                }
                Err(error) => return Err(format!("Offline preview unavailable: {error}")),
            }
        }
        match &self.local {
            Local::Running(local) => Ok(local),
            _ => Err("Offline preview unavailable: this window has no renderer".to_owned()),
        }
    }

    fn index(&self, id: PreviewId) -> Option<usize> {
        self.previews.iter().position(|p| p.id == id)
    }

    fn select_default(&mut self) {
        if self
            .selected
            .is_none_or(|id| self.index(id).is_none() || self.is_inline(id))
        {
            self.selected = self
                .previews
                .iter()
                .find(|p| !self.is_inline(p.id))
                .map(|p| p.id);
        }
    }

    /// The artifacts that came through `open_preview` become previews.
    fn accept_queue(&mut self, ctx: &mut FeatureContext<'_>) {
        // An Open, whichever way it came, ends the live page of the conversation before the
        // places are counted: the card shows its still picture again and the pane takes over.
        if !self.queue.is_empty() {
            self.close_inline(ctx);
        }
        while let Some(artifact) = self.queue.pop_front() {
            if let Some(existing) = self.previews.iter().find(|p| p.artifact == artifact) {
                let id = existing.id;
                self.selected = Some(id);
                if matches!(existing.phase, Phase::Lost(_) | Phase::Unavailable(_)) {
                    self.requests.push(UiRequest::Reopen(id));
                }
                continue;
            }
            if self.previews.len() >= MAX_PREVIEWS {
                self.notice = Some(format!(
                    "Up to {MAX_PREVIEWS} previews can be open at once. Close one, then open this again."
                ));
                continue;
            }
            self.next_preview += 1;
            self.previews
                .push(Preview::new(self.next_preview, artifact));
            self.selected = Some(self.next_preview);
        }
        self.sync_foreground();
    }

    fn remove_preview(&mut self, id: PreviewId, ctx: &mut FeatureContext<'_>) {
        if let Some(reading) = self.reading.filter(|r| r.target == ReadTarget::Preview(id)) {
            ctx.cancel_html(reading.scope);
            self.reading = None;
        }
        self.previews.retain(|p| p.id != id);
        self.select_default();
        self.sync_foreground();
    }

    // ---- drive ----------------------------------------------------------

    fn drive(&mut self, ctx: &mut FeatureContext<'_>) {
        let now = self.clock.now();
        self.wake = None;
        for request in mem::take(&mut self.requests) {
            self.apply_request(request, ctx);
        }
        self.poll();
        for idx in 0..self.previews.len() {
            if self.previews[idx].phase == Phase::Starting && !self.is_inline(self.previews[idx].id)
            {
                self.open_local(idx);
            }
        }
        self.start_read(ctx, false);
        for idx in 0..self.previews.len() {
            if !self.is_inline(self.previews[idx].id) {
                self.drive_preview(idx, now);
            }
        }
        self.sync_foreground();
        self.drive_snapshots(ctx);
    }

    fn apply_request(&mut self, request: UiRequest, ctx: &mut FeatureContext<'_>) {
        match request {
            UiRequest::Close(id) => self.remove_preview(id, ctx),
            UiRequest::Reopen(id) => {
                let Some(idx) = self.index(id) else { return };
                let p = &mut self.previews[idx];
                if matches!(p.phase, Phase::Lost(_) | Phase::Unavailable(_)) {
                    p.drop_page();
                    p.head = None;
                    p.source = None;
                    p.status = None;
                    p.phase = Phase::Waiting;
                    self.selected = Some(id);
                }
            }
            UiRequest::Do(id, action) => {
                if let Some(idx) = self.index(id)
                    && self.previews[idx].is_open()
                {
                    self.previews[idx].queue(action);
                }
            }
        }
    }

    /// The next page waiting for its turn is read, when no other read is in flight (the
    /// connection reads one at a time). The live page of the conversation and the pane's pages
    /// take their turns apart: `inline` says whose turn it is.
    fn start_read(&mut self, ctx: &mut FeatureContext<'_>, inline: bool) {
        if self.reading.is_some() || !self.online || !ctx.connected() {
            return;
        }
        let Some(idx) = self
            .previews
            .iter()
            .position(|p| p.phase == Phase::Waiting && self.is_inline(p.id) == inline)
        else {
            return;
        };
        let selection = ctx.selection();
        let p = &mut self.previews[idx];
        if selection.project.as_ref() != Some(&p.artifact.project)
            || selection.thread.as_ref() != Some(&p.artifact.thread)
        {
            p.phase = Phase::Lost(LOST_STALE_OPEN.to_owned());
            return;
        }
        self.next_read += 1;
        let scope = HtmlReadScope {
            connection: self.connection,
            selection: self.selection,
            tab: self.next_read,
            kind: HtmlReadKind::PaneOpen,
        };
        p.phase = Phase::Reading(scope.tab);
        p.status = None;
        self.reading = Some(Reading {
            target: ReadTarget::Preview(p.id),
            scope,
        });
        ctx.read_html(scope, p.artifact.clone());
    }

    /// What the local renderer reports: a tab that opened, or ended.
    fn poll(&mut self) {
        for p in &mut self.previews {
            let Some(status) = p.tab.as_ref().map(|tab| tab.status()) else {
                continue;
            };
            match status {
                Status::Opening => {}
                Status::Ready(viewport) => {
                    p.viewport = Some(viewport);
                    if p.resize_sent == Some(viewport) {
                        p.resize_sent = None;
                    }
                    if p.phase == Phase::Opening {
                        p.phase = Phase::Open;
                        p.head = None;
                    }
                }
                Status::Ended(error) => {
                    Self::fail(p, error.to_string(), is_unavailable(&error));
                }
            }
        }
    }

    /// The page cannot be shown: `reason` is said, and with `unavailable` (the renderer is
    /// what is missing) so is its source.
    fn fail(p: &mut Preview, reason: String, unavailable: bool) {
        p.drop_page();
        if unavailable {
            p.source = p.head.take().map(|(head, cut)| Source::head(&head, cut));
            p.phase = Phase::Unavailable(reason);
        } else {
            p.head = None;
            p.phase = Phase::Lost(reason);
        }
    }

    /// The verified page goes to the local renderer, which opens a tab for it. While every place
    /// is held by a tab that is being closed the page stays held: the Open is sent once the
    /// helper has confirmed a close (a place that is not free would refuse it, and the close of
    /// the tab it replaced would then have been for nothing).
    fn open_local(&mut self, idx: usize) {
        if self.pane_room() == PaneRoom::Closing {
            return;
        }
        let Some(page) = self.previews[idx].page.take() else {
            self.previews[idx].phase = Phase::Lost("The page is no longer held".to_owned());
            return;
        };
        let viewport = self.previews[idx].want_viewport.unwrap_or(OPEN_VIEWPORT);
        let scope = self.scope();
        let result = match (scope, self.local()) {
            (Some(scope), Ok(local)) => local
                .open(
                    scope,
                    Open {
                        html: page,
                        viewport,
                        frame_rate: FRAME_RATE,
                        timeout_ms: OPEN_TIMEOUT_MS,
                    },
                )
                .map_err(|error| (error.to_string(), is_unavailable(&error))),
            (None, _) => Err((LOST_CONNECTION.to_owned(), false)),
            (_, Err(reason)) => Err((reason, true)),
        };
        let p = &mut self.previews[idx];
        match result {
            Ok(tab) => {
                p.tab = Some(tab);
                p.phase = Phase::Opening;
            }
            Err((reason, unavailable)) => Self::fail(p, reason, unavailable),
        }
    }

    /// The next requests for one tab: whether it is shown, its size, what the person asked
    /// for, input.
    fn drive_preview(&mut self, idx: usize, now: Instant) {
        let selected = self.selected == Some(self.previews[idx].id);
        let p = &mut self.previews[idx];
        let Some(tab) = &p.tab else { return };
        let want = p.visible && selected;
        if want != p.told_visible {
            tab.set_visible(want);
            p.told_visible = want;
            if !want {
                p.picture.clear();
                p.shown = None;
            }
        }
        if !p.is_open() {
            return;
        }
        if let Some(wake) = send_resize(p, now) {
            merge_wake(&mut self.wake, wake);
        }
        let Some(tab) = &p.tab else { return };
        if matches!(p.capture, Capture::Receiving | Capture::Decoding(_)) {
            p.actions.retain(|a| *a != Action::Capture);
        }
        if p.in_flight.is_none()
            && let Some(&action) = p.actions.front()
        {
            let asked = match action {
                Action::Capture => LocalAction::Capture {
                    timeout_ms: CAPTURE_TIMEOUT_MS,
                },
                Action::Notices => LocalAction::Notices,
                Action::Inspect(kind) => LocalAction::Inspect(kind),
            };
            if tab.request(asked) {
                p.actions.pop_front();
                p.in_flight = Some(action);
                if action == Action::Capture {
                    p.capture_picture.clear();
                    p.capture = Capture::Receiving;
                }
            }
        }
        while let Some(input) = p.input.pop() {
            tab.input(input);
        }
    }

    // ---- frames and results -----------------------------------------------

    fn ingest(&mut self, egui_ctx: &egui::Context) {
        for idx in 0..self.previews.len() {
            if !self.is_inline(self.previews[idx].id) {
                self.ingest_preview(idx, egui_ctx);
            }
        }
    }

    /// What the tab of one preview has for the window: its newest frame, the answer to what was
    /// asked of it, and a capture that finished decoding.
    fn ingest_preview(&mut self, idx: usize, egui_ctx: &egui::Context) {
        {
            let p = &mut self.previews[idx];
            let Some(tab) = &p.tab else { return };
            if let Some(text) = tab.take_clipboard() {
                egui_ctx.copy_text(text);
            }
            if let Some(frame) = tab.take_frame() {
                match bgra_to_image(&frame) {
                    Ok(image) => {
                        p.shown = Some([frame.width, frame.height]);
                        self.frames_shown += 1;
                        p.picture
                            .show(egui_ctx, "browser-preview", image, Some(frame.seq));
                        p.status = None;
                    }
                    Err(error) => p.status = Some(error.describe()),
                }
            }
            if let Some(result) = tab.take_result() {
                self.results_taken += 1;
                let asked = p.in_flight.take();
                match result {
                    Ok(ActionResult::Capture(png)) => {
                        p.capture = if png.len() as u64 > MAX_CAPTURE_BLOB_BYTES {
                            Capture::Failed(format!(
                                "The capture is too large ({} bytes)",
                                png.len()
                            ))
                        } else {
                            match DecodeJob::start(png, egui_ctx.clone(), &self.decoders) {
                                Some(job) => Capture::Decoding(job),
                                None => Capture::Failed(
                                    "Too many images are being decoded. Wait a moment and try again."
                                        .to_owned(),
                                ),
                            }
                        };
                    }
                    Ok(ActionResult::Notices(notices)) => {
                        let (blocked, a) = bounded_lines(&notices.blocked);
                        let (dialogs, b) = bounded_lines(&notices.dialogs);
                        p.notices = Some(Notices {
                            blocked,
                            dialogs,
                            truncated: a || b,
                        });
                    }
                    Ok(ActionResult::Inspect(kind, value)) => {
                        let pretty = serde_json::to_string_pretty(&value).unwrap_or_default();
                        let (text, truncated) = bounded(&pretty, MAX_RESULT_BYTES);
                        p.inspection = Some(Inspection {
                            label: kind.label(),
                            text,
                            truncated,
                        });
                    }
                    Err(error) => match asked {
                        Some(Action::Capture) => {
                            p.capture_picture.clear();
                            p.capture = Capture::Failed(format!("Capture failed: {error}"));
                        }
                        other => {
                            let what = match other {
                                Some(Action::Notices) => "Reading notices",
                                Some(Action::Inspect(_)) => "Inspection",
                                _ => "Operation",
                            };
                            p.status = Some(format!("{what} failed: {error}"));
                        }
                    },
                }
            }
            if let Capture::Decoding(job) = &p.capture
                && let Some(result) = job.poll()
            {
                match result {
                    Ok(image) => {
                        p.capture_picture
                            .show(egui_ctx, "browser-capture", image, None);
                        p.capture = Capture::Idle;
                    }
                    Err(error) => {
                        p.capture_picture.clear();
                        p.capture = Capture::Failed(error.describe());
                    }
                }
            }
        }
    }
}

impl Feature for BrowserFeature {
    fn id(&self) -> FeatureId {
        FeatureId::Browser
    }

    fn title(&self) -> &'static str {
        "Browser"
    }

    fn availability(&self) -> Availability {
        Availability::Implemented {
            required: &[Capability::Commands, Capability::Queries],
        }
    }

    fn reset(&mut self) {
        self.observation.reset();
        self.online = true;
        // An open that was asked for and not yet taken belongs to the session it was asked in
        // (a card's Open, an artifact's preview): a new snapshot does not carry it over. A
        // read in flight and a page already running are on this connection and stay.
        self.queue.clear();
        #[cfg(any(unix, windows))]
        self.external.overtaken();
        for p in &mut self.previews {
            if p.phase == Phase::Waiting {
                p.phase = Phase::Lost(LOST_STALE_OPEN.to_owned());
            }
        }
        // A picture in the making belongs to the projection it was started in.
        self.reset_snapshots();
        self.sync_scope();
    }

    fn event(&mut self, event: &UiEvent) {
        self.observation.event(event);
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        if observation::owns_tag(tag) {
            self.observation.reply(tag, reply);
        }
    }

    fn data(&mut self, tag: u64, notice: DataNotice) {
        if observation::owns_tag(tag) {
            self.observation.data(tag, notice);
        }
    }

    fn open_preview(&mut self, artifact: ArtifactRef) {
        if self.queue.contains(&artifact) {
            return;
        }
        if self.queue.len() >= MAX_QUEUED {
            self.queue.pop_front();
        }
        self.queue.push_back(artifact);
    }

    fn html_scope(&self) -> Option<HtmlReadScope> {
        self.reading.map(|r| r.scope)
    }

    fn html_snapshot_scope(&self) -> Option<HtmlReadScope> {
        self.snapshots.scope()
    }

    fn html_read(
        &mut self,
        scope: HtmlReadScope,
        result: Result<(ArtifactRef, Vec<u8>), HtmlReadError>,
    ) {
        if scope.kind == HtmlReadKind::CardSnapshot {
            self.snapshots.arrived(scope, result);
            return;
        }
        self.snapshots.release();
        let Some(reading) = self.reading.take_if(|r| r.scope == scope) else {
            return;
        };
        let preview = match reading.target {
            ReadTarget::Preview(preview) => preview,
            #[cfg(any(unix, windows))]
            ReadTarget::External => {
                self.external.read(scope, result);
                return;
            }
        };
        let Some(idx) = self.index(preview) else {
            return;
        };
        let p = &mut self.previews[idx];
        if p.phase != Phase::Reading(scope.tab) {
            return;
        }
        match result {
            Ok((artifact, page)) if artifact == p.artifact => {
                p.head = Some((
                    page[..page.len().min(MAX_SOURCE_BYTES)].to_vec(),
                    page.len() > MAX_SOURCE_BYTES,
                ));
                p.page = Some(page);
                p.phase = Phase::Starting;
            }
            Ok(_) => p.phase = Phase::Lost("Unexpected reply from the core".to_owned()),
            Err(error) => p.phase = Phase::Lost(format!("Could not read the page: {error}")),
        }
        self.sync_foreground();
    }

    fn disconnected(&mut self) {
        self.observation.disconnected();
        self.queue.clear();
        #[cfg(any(unix, windows))]
        self.external.overtaken();
        self.online = false;
        self.connection += 1;
        self.reading = None;
        self.reset_snapshots();
        // Every page started under the connection that is gone ends, and with it its tab.
        for p in &mut self.previews {
            if !matches!(p.phase, Phase::Lost(_) | Phase::Unavailable(_)) {
                p.drop_page();
                p.head = None;
                p.phase = Phase::Lost(LOST_CONNECTION.to_owned());
            }
            p.visible = false;
        }
        self.sync_scope();
    }

    fn observe_run(
        &mut self,
        target: workbench_protocol::namespaces::browser::observation::ObservationTarget,
    ) {
        self.observation.observe_run(target);
    }

    fn selection_changed(&mut self, ctx: &mut FeatureContext<'_>) {
        // What waits to be taken was asked for in the conversation that was selected then.
        let now = ctx.selection();
        self.queue.retain(|artifact| {
            now.project.as_ref() == Some(&artifact.project)
                && now.thread.as_ref() == Some(&artifact.thread)
        });
        // A page belongs to its conversation: another one, or the same one again later, starts
        // a new scope, and the pages of the old one end with their tabs.
        self.selection += 1;
        #[cfg(any(unix, windows))]
        self.external.overtaken();
        if let Some(reading) = self.reading.take() {
            ctx.cancel_html(reading.scope);
        }
        // The pictures of the conversation left are not kept for its return.
        self.reset_snapshots();
        ctx.cache().card_snapshots.clear();
        self.previews.clear();
        self.inline = None;
        self.selected = None;
        self.sync_scope();
        self.observation.selection_changed(ctx);
    }

    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        self.observation.maintain(ctx, visibility);
        if visibility.is_visible() {
            // `render` follows and does the work with the texture context.
            return;
        }
        if visibility.minimized {
            self.snapshots.clear_wanted();
        }
        // Collapsed, minimized or unavailable: nothing is on screen, so no frame is wanted.
        // The drive step tells each tab it is hidden, which stops its frames.
        for p in &mut self.previews {
            p.visible = false;
        }
        self.drive(ctx);
        if visibility.minimized {
            // No card is drawn: the live page has nothing on screen to say, so it is hidden.
            self.drive_inline(ctx);
        }
    }

    fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        self.observation.render(ui, ctx);
        let egui_ctx = ui.ctx().clone();
        self.accept_queue(ctx);
        self.poll();
        self.ingest(&egui_ctx);
        self.draw(ui);
        self.drive(ctx);
        if let Some(at) = self.wake {
            egui_ctx.request_repaint_after(at.saturating_duration_since(self.clock.now()));
        }
        if let Some(wait) = self.observation.relist_in(self.clock.now()) {
            egui_ctx.request_repaint_after(wait);
        }
    }

    fn as_browser(&self) -> Option<&BrowserFeature> {
        Some(self)
    }

    fn as_browser_mut(&mut self) -> Option<&mut BrowserFeature> {
        Some(self)
    }
}

#[cfg(all(test, target_os = "linux"))]
impl BrowserFeature {
    /// A mailbox-only owner for a test to play the helper of.
    pub(in crate::core_client) fn attach_test_preview(&mut self, local: LocalPreview) {
        local.set_scope(self.scope());
        self.local = Local::Running(local);
    }

    pub(in crate::core_client) fn test_preview(&self) -> Option<&LocalPreview> {
        match &self.local {
            Local::Running(local) => Some(local),
            _ => None,
        }
    }
}
