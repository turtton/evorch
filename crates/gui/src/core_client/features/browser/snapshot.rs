//! Card snapshots: one still picture of each page card in view, taken once by the helper
//! this window owns and shown on the card; Open still opens the page itself in the pane.
//!
//! One snapshot at a time, newest visible card first. A snapshot is: the verified page read
//! over the connection's one reader (only when it is free), a short-lived tab of the owner
//! (opened at a fixed size, captured once, closed), and a reduction to a small picture on a
//! background thread. The picture is put on the [`CardBoard`] of the projection the
//! feature is working for; a result of an earlier connection, conversation or projection is
//! dropped. Nothing is retried: a card that failed stays failed until its projection or
//! conversation changes, and one that merely gave way to an Open is asked for again.
use std::sync::{Arc, Mutex};

use egui::ColorImage;
use workbench_protocol::namespaces::artifacts::ArtifactRef;

use super::{BrowserFeature, Local, frame, preview::Phase};
use crate::core_client::{
    card_snapshots::{CardBoard, THUMB_HEIGHT, THUMB_WIDTH},
    connection::html_artifact::{HtmlReadError, HtmlReadKind, HtmlReadScope},
    features::FeatureContext,
    local_preview::{ActionResult, Error, SnapshotRoom, Status, Tab},
};

type Decoded = Arc<Mutex<Option<Result<ColorImage, String>>>>;
type Page = Result<(ArtifactRef, Vec<u8>), HtmlReadError>;

#[derive(Default)]
enum Stage {
    #[default]
    Idle,
    /// The page is being read; the connection owes an answer for `scope`.
    Reading {
        artifact: ArtifactRef,
        scope: HtmlReadScope,
    },
    /// The read has come back; the next pass takes it.
    Arrived {
        artifact: ArtifactRef,
        scope: HtmlReadScope,
        result: Page,
    },
    /// The owner has the page in a tab of its own.
    Making { artifact: ArtifactRef, tab: Tab },
    /// The Capture is being reduced on a background thread.
    Reducing {
        artifact: ArtifactRef,
        done: Decoded,
    },
}

#[derive(Default)]
pub(super) struct Snapshots {
    /// The cards in view when the conversation was last drawn, in the order drawn.
    wanted: Vec<ArtifactRef>,
    stage: Stage,
    next_request: u64,
    /// The helper is gone or cannot start: no more snapshots are asked for until the
    /// projection, the conversation or the connection changes.
    stopped: bool,
    /// The reader said it was busy: nothing is asked for until the read that holds it ends.
    held_back: bool,
    /// Pictures that could not be kept (every place was held by a card in view): not made again
    /// until what is in view changes.
    deferred: Vec<ArtifactRef>,
    /// Reads to take back from the connection at the next pass.
    cancel: Vec<HtmlReadScope>,
}

impl Snapshots {
    #[cfg(all(test, target_os = "linux"))]
    pub fn busy(&self) -> bool {
        !matches!(self.stage, Stage::Idle)
    }

    /// The cards in view now. True when that changed what is asked for.
    pub fn want(&mut self, shown: Vec<ArtifactRef>) -> bool {
        let changed = self.wanted != shown;
        if changed {
            self.deferred.clear();
        }
        self.wanted = shown;
        changed
    }

    pub fn wanted(&self) -> &[ArtifactRef] {
        &self.wanted
    }

    /// The read the connection owes, if any.
    pub fn scope(&self) -> Option<HtmlReadScope> {
        match &self.stage {
            Stage::Reading { scope, .. } => Some(*scope),
            _ => None,
        }
    }

    pub fn arrived(&mut self, scope: HtmlReadScope, result: Page) {
        if let Stage::Reading {
            artifact,
            scope: waiting,
        } = &self.stage
            && *waiting == scope
        {
            self.stage = Stage::Arrived {
                artifact: artifact.clone(),
                scope,
                result,
            };
        }
    }

    /// Drops what is in flight (its tab closes with it) and everything decided so far.
    pub fn reset(&mut self) {
        if let Some(scope) = self.scope() {
            self.cancel.push(scope);
        }
        self.stage = Stage::Idle;
        self.stopped = false;
        self.held_back = false;
        // What was in view belongs to the frame drawn before the change: the next frame says.
        self.wanted.clear();
        self.deferred.clear();
    }

    /// A read of the pane ended: the reader is free again.
    pub fn release(&mut self) {
        self.held_back = false;
    }

    pub fn clear_wanted(&mut self) {
        self.wanted.clear();
    }
}

/// An error that says the helper cannot be used any more in this generation.
fn helper_lost(error: &Error) -> bool {
    matches!(
        error,
        Error::Start(_)
            | Error::CleanupUnconfirmed(_)
            | Error::Gone(_)
            | Error::Ipc(renderer_ipc::ClientError::Closed(_))
    )
}

impl BrowserFeature {
    /// The window is leaving a conversation or a projection: nothing of the earlier one is
    /// kept or asked for.
    pub(super) fn reset_snapshots(&mut self) {
        self.snapshots.reset();
    }

    /// A pane Open is on its way to being shown: its page is waited for, read, or handed to the
    /// owner, or the owner is opening it (`Opening` ends when the pane is ready). Cards wait for
    /// all of it, so a card is not read or asked for again while the pane is not yet ready.
    fn pane_wants_the_reader(&self) -> bool {
        self.reading.is_some()
            || self.previews.iter().any(|p| {
                matches!(
                    p.phase,
                    Phase::Waiting | Phase::Reading(_) | Phase::Starting | Phase::Opening
                )
            })
    }

    fn snapshot_scope(&self, request: u64) -> HtmlReadScope {
        HtmlReadScope {
            connection: self.connection,
            selection: self.selection,
            tab: request,
            kind: HtmlReadKind::CardSnapshot,
        }
    }

    fn current_snapshot(&self, scope: HtmlReadScope) -> bool {
        scope.kind == HtmlReadKind::CardSnapshot
            && scope.connection == self.connection
            && scope.selection == self.selection
            && self.online
    }

    pub(super) fn drive_snapshots(&mut self, ctx: &mut FeatureContext<'_>) {
        for scope in std::mem::take(&mut self.snapshots.cancel) {
            ctx.cancel_html(scope);
        }
        let board = ctx.cache().card_snapshots.handle();
        // What was put back for a card now drawn as a still picture has been shown.
        board.seen(self.snapshots.wanted());
        self.advance_snapshot(ctx, &board);
        // One step may finish the snapshot in flight; the next card then gets its turn at once.
        if matches!(self.snapshots.stage, Stage::Idle) {
            self.start_snapshot(ctx, &board);
        }
    }

    fn advance_snapshot(&mut self, ctx: &mut FeatureContext<'_>, board: &CardBoard) {
        match std::mem::take(&mut self.snapshots.stage) {
            Stage::Idle => {}
            stage @ Stage::Reading { .. } => self.snapshots.stage = stage,
            Stage::Arrived {
                artifact,
                scope,
                result,
            } => self.snapshot_arrived(ctx, board, artifact, scope, result),
            Stage::Making { artifact, tab } => {
                let outcome = match tab.take_result() {
                    Some(result) => Some(result),
                    None => match tab.status() {
                        Status::Ended(error) => Some(Err(error)),
                        _ => None,
                    },
                };
                match outcome {
                    None => self.snapshots.stage = Stage::Making { artifact, tab },
                    Some(Ok(ActionResult::Capture(png))) => {
                        #[cfg_attr(not(target_os = "linux"), allow(clippy::drop_non_drop))]
                        drop(tab);
                        self.reduce_snapshot(artifact, png);
                    }
                    Some(Ok(_)) => {
                        board.failed(&artifact);
                    }
                    // Not a failure: an Open took the place, or the scope it was made for ended.
                    Some(Err(Error::Superseded | Error::Cancelled)) => board.forget(&artifact),
                    Some(Err(error)) => {
                        tracing::debug!(%error, "card snapshot failed");
                        if helper_lost(&error) {
                            self.snapshots.stopped = true;
                        }
                        board.failed(&artifact);
                    }
                }
            }
            Stage::Reducing { artifact, done } => {
                let result = done.lock().unwrap().take();
                match result {
                    None => self.snapshots.stage = Stage::Reducing { artifact, done },
                    Some(Ok(image)) => {
                        if !board.ready(&artifact, image, self.snapshots.wanted()) {
                            board.forget(&artifact);
                            self.snapshots.deferred.push(artifact);
                        }
                    }
                    Some(Err(error)) => {
                        tracing::debug!(error, "card snapshot picture could not be made");
                        board.failed(&artifact);
                    }
                }
            }
        }
    }

    /// The reader answered: the page is checked once more against what is still wanted, and
    /// goes to the owner.
    fn snapshot_arrived(
        &mut self,
        ctx: &FeatureContext<'_>,
        board: &CardBoard,
        artifact: ArtifactRef,
        scope: HtmlReadScope,
        result: Page,
    ) {
        // Gave way to an Open or to a busy reader: asked for again once the pane is quiet.
        if matches!(result, Err(HtmlReadError::Busy)) {
            self.snapshots.held_back = true;
        }
        if matches!(
            result,
            Err(HtmlReadError::Busy | HtmlReadError::Replaced | HtmlReadError::Cancelled)
        ) {
            return;
        }
        if !self.current_snapshot(scope) || !ctx.connected() || self.snapshots.stopped {
            return;
        }
        let page = match result {
            Ok((read, page)) if read == artifact => page,
            Ok(_) => {
                board.failed(&artifact);
                return;
            }
            Err(error) => {
                tracing::debug!(%error, "card snapshot page could not be read");
                board.failed(&artifact);
                return;
            }
        };
        // Out of view by now: nothing is opened for it.
        if !self.snapshots.wanted.contains(&artifact) || self.pane_wants_the_reader() {
            return;
        }
        let Some(open_scope) = self.scope() else {
            return;
        };
        let opened = match self.local() {
            Ok(local) => local.open_snapshot(open_scope, page),
            Err(_) => Err(Error::Start("this window has no renderer".into())),
        };
        match opened {
            Ok(tab) => {
                board.making(&artifact);
                self.snapshots.stage = Stage::Making { artifact, tab };
            }
            // A place is taken by pane tabs or an Open: this is not the card's failure.
            Err(Error::Full | Error::Busy | Error::Cancelled) => {}
            Err(error) => {
                tracing::debug!(%error, "card snapshot could not be started");
                if helper_lost(&error) {
                    self.snapshots.stopped = true;
                    board.unavailable(&artifact);
                } else {
                    board.failed(&artifact);
                }
            }
        }
    }

    fn snapshot_room(&mut self) -> SnapshotRoom {
        let scope = self.scope();
        match (&self.local, scope) {
            (Local::Running(local), Some(scope)) => local.snapshot_room(scope),
            (Local::Running(_), None) => SnapshotRoom::Wait,
            _ => SnapshotRoom::Free,
        }
    }

    fn reduce_snapshot(&mut self, artifact: ArtifactRef, png: Vec<u8>) {
        let done: Decoded = Arc::default();
        let slot = Arc::clone(&done);
        let repaint = self.repaint.clone();
        let spawned = std::thread::Builder::new()
            .name("card-snapshot-reduce".into())
            .spawn(move || {
                let result = frame::decode_thumbnail(&png, THUMB_WIDTH, THUMB_HEIGHT)
                    .map_err(|error| error.describe());
                drop(png);
                *slot.lock().unwrap() = Some(result);
                if let Some(repaint) = repaint {
                    repaint();
                }
            });
        self.snapshots.stage = match spawned {
            Ok(_) => Stage::Reducing { artifact, done },
            Err(error) => {
                *done.lock().unwrap() = Some(Err(error.to_string()));
                Stage::Reducing { artifact, done }
            }
        };
    }

    /// Asks for the newest card in view that has no picture, no failure and no turn taken.
    fn start_snapshot(&mut self, ctx: &mut FeatureContext<'_>, board: &CardBoard) {
        if !self.online
            || !ctx.connected()
            || ctx.reads_held()
            || self.snapshots.stopped
            || self.snapshots.held_back
        {
            return;
        }
        let selection = ctx.selection().clone();
        let candidates: Vec<ArtifactRef> = self.snapshots.wanted.iter().rev().cloned().collect();
        for artifact in candidates {
            if board.known(&artifact) || self.snapshots.deferred.contains(&artifact) {
                continue;
            }
            // Only the pages D opens: those of the conversation shown.
            if selection.project.as_ref() != Some(&artifact.project)
                || selection.thread.as_ref() != Some(&artifact.thread)
            {
                board.unavailable(&artifact);
                continue;
            }
            if matches!(self.local, Local::Unconfigured) {
                board.unavailable(&artifact);
                continue;
            }
            if self.pane_wants_the_reader() {
                return;
            }
            // Before the page is read: a read that finds no place would be repeated for nothing.
            match self.snapshot_room() {
                SnapshotRoom::Free => {}
                SnapshotRoom::Wait => return,
                SnapshotRoom::Lost => {
                    self.snapshots.stopped = true;
                    board.unavailable(&artifact);
                    return;
                }
            }
            self.snapshots.next_request += 1;
            let request = self.snapshots.next_request;
            let scope = self.snapshot_scope(request);
            self.snapshots.stage = Stage::Reading {
                artifact: artifact.clone(),
                scope,
            };
            ctx.snapshot_html(scope, artifact);
            return;
        }
    }
}
