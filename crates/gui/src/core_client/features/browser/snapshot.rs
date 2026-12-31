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
//!
//! The one snapshot at a time also serves the lane board (F2b): the pages of an expanded
//! lane's thread, under that lane's grant, which is asked again at every step. A lane's page
//! is read and opened only by [`BrowserFeature::drive_lane_snapshots`], once every area has
//! said what it drew; the conversation's cards go first.
use std::sync::{Arc, Mutex};

use egui::ColorImage;
use workbench_protocol::namespaces::artifacts::ArtifactRef;

use super::{BrowserFeature, Local, frame, preview::Phase};
use crate::core_client::{
    card_snapshots::{CardBoard, Holder, THUMB_HEIGHT, THUMB_WIDTH},
    connection::html_artifact::{HtmlReadError, HtmlReadKind, HtmlReadScope},
    features::{FeatureContext, lanes::grants::LanePage},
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
        holder: Holder,
        artifact: ArtifactRef,
        scope: HtmlReadScope,
    },
    /// The read has come back; the next pass takes it (a lane's page: the next lane step).
    Arrived {
        holder: Holder,
        artifact: ArtifactRef,
        scope: HtmlReadScope,
        result: Page,
    },
    /// The owner has the page in a tab of its own.
    Making {
        holder: Holder,
        artifact: ArtifactRef,
        tab: Tab,
    },
    /// The Capture is being reduced on a background thread.
    Reducing {
        holder: Holder,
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
    deferred: Vec<(Holder, ArtifactRef)>,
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
            holder,
            artifact,
            scope: waiting,
        } = &self.stage
            && *waiting == scope
        {
            // A pane reply may release the reader before the next draw.
            if matches!(result, Err(HtmlReadError::Busy)) {
                self.held_back = true;
            }
            self.stage = Stage::Arrived {
                holder: holder.clone(),
                artifact: artifact.clone(),
                scope,
                result,
            };
        }
    }

    /// What is in view changed (also on the lane board): a picture that found no place is
    /// made again.
    pub fn release_deferred(&mut self) -> bool {
        let held = !self.deferred.is_empty();
        self.deferred.clear();
        held
    }

    fn is_deferred(&self, holder: &Holder, artifact: &ArtifactRef) -> bool {
        self.deferred
            .iter()
            .any(|(held, page)| held == holder && page == artifact)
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

    /// Whether a picture may still be made for `holder`: a lane board only while the grant
    /// it was started under stands.
    fn granted(&self, holder: &Holder, artifact: &ArtifactRef) -> bool {
        match holder {
            Holder::Selected => true,
            Holder::LaneBoard { lead, grant } => {
                self.grants
                    .lock()
                    .grant(&artifact.project, lead, &artifact.thread)
                    == Some(*grant)
            }
        }
    }

    /// The snapshot read still waited for. One whose grant ended is no longer waited for.
    pub(super) fn snapshot_read(&self) -> Option<HtmlReadScope> {
        match &self.snapshots.stage {
            Stage::Reading {
                holder,
                artifact,
                scope,
            } if self.granted(holder, artifact) => Some(*scope),
            _ => None,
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
        // A lane read whose grant ended is taken back. The connection also reclaims it, should
        // the Cancel not get through.
        if let Some(scope) = self.snapshots.scope()
            && self.snapshot_read().is_none()
        {
            ctx.cancel_html(scope);
            self.snapshots.stage = Stage::Idle;
        }
        let board = ctx.cache().card_snapshots.handle();
        let grants = self.grants.lock().clone();
        board.purge(&grants);
        // What was put back for a card now drawn as a still picture has been shown.
        board.seen(self.snapshots.wanted());
        self.advance_snapshot(ctx, &board, None);
        // One step may finish the snapshot in flight; the next card then gets its turn at once.
        if matches!(self.snapshots.stage, Stage::Idle) {
            self.start_snapshot(ctx, &board);
        }
    }

    /// The lane board's turn, after every area of the pass has drawn: `pages` are the lanes'
    /// pages in view in this pass.
    pub(in crate::core_client::features) fn drive_lane_snapshots(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        pages: &[LanePage],
    ) {
        let board = ctx.cache().card_snapshots.handle();
        if matches!(
            self.snapshots.stage,
            Stage::Arrived {
                holder: Holder::LaneBoard { .. },
                ..
            }
        ) {
            self.advance_snapshot(ctx, &board, Some(pages));
        }
        if matches!(self.snapshots.stage, Stage::Idle) {
            self.start_lane_snapshot(ctx, &board, pages);
        }
    }

    /// `pages` is `None` in a turn that does not know what the lane board drew: a lane's page
    /// that has arrived then waits for the lane step.
    fn advance_snapshot(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        board: &CardBoard,
        pages: Option<&[LanePage]>,
    ) {
        match std::mem::take(&mut self.snapshots.stage) {
            Stage::Idle => {}
            stage @ Stage::Reading { .. } => self.snapshots.stage = stage,
            Stage::Arrived {
                holder,
                artifact,
                scope,
                result,
            } => {
                if !self.granted(&holder, &artifact) {
                    return;
                }
                let in_view = match (&holder, pages) {
                    (Holder::Selected, _) => self.snapshots.wanted.contains(&artifact),
                    (Holder::LaneBoard { .. }, Some(pages)) => pages
                        .iter()
                        .any(|page| page.artifact == artifact && page.holder() == holder),
                    (Holder::LaneBoard { .. }, None) => {
                        self.snapshots.stage = Stage::Arrived {
                            holder,
                            artifact,
                            scope,
                            result,
                        };
                        return;
                    }
                };
                self.snapshot_arrived(ctx, board, holder, artifact, scope, result, in_view);
            }
            Stage::Making {
                holder,
                artifact,
                tab,
            } => {
                if !self.granted(&holder, &artifact) {
                    #[cfg_attr(not(target_os = "linux"), allow(clippy::drop_non_drop))]
                    drop(tab);
                    board.forget_for(&holder, &artifact);
                    return;
                }
                let outcome = match tab.take_result() {
                    Some(result) => Some(result),
                    None => match tab.status() {
                        Status::Ended(error) => Some(Err(error)),
                        _ => None,
                    },
                };
                match outcome {
                    None => {
                        self.snapshots.stage = Stage::Making {
                            holder,
                            artifact,
                            tab,
                        }
                    }
                    Some(Ok(ActionResult::Capture(png))) => {
                        #[cfg_attr(not(target_os = "linux"), allow(clippy::drop_non_drop))]
                        drop(tab);
                        self.reduce_snapshot(holder, artifact, png);
                    }
                    Some(Ok(_)) => {
                        board.failed_for(&holder, &artifact);
                    }
                    // Not a failure: an Open took the place, or the scope it was made for ended.
                    Some(Err(Error::Superseded | Error::Cancelled)) => {
                        board.forget_for(&holder, &artifact);
                    }
                    Some(Err(error)) => {
                        tracing::debug!(%error, "card snapshot failed");
                        if helper_lost(&error) {
                            self.snapshots.stopped = true;
                        }
                        board.failed_for(&holder, &artifact);
                    }
                }
            }
            Stage::Reducing {
                holder,
                artifact,
                done,
            } => {
                if !self.granted(&holder, &artifact) {
                    board.forget_for(&holder, &artifact);
                    return;
                }
                let result = done.lock().unwrap().take();
                match result {
                    None => {
                        self.snapshots.stage = Stage::Reducing {
                            holder,
                            artifact,
                            done,
                        }
                    }
                    Some(Ok(image)) => {
                        if !board.ready_for(&holder, &artifact, image, self.snapshots.wanted()) {
                            board.forget_for(&holder, &artifact);
                            self.snapshots.deferred.push((holder, artifact));
                        }
                    }
                    Some(Err(error)) => {
                        tracing::debug!(error, "card snapshot picture could not be made");
                        board.failed_for(&holder, &artifact);
                    }
                }
            }
        }
    }

    /// The reader answered: the page is checked once more against what is still wanted, and
    /// goes to the owner.
    #[allow(clippy::too_many_arguments)]
    fn snapshot_arrived(
        &mut self,
        ctx: &FeatureContext<'_>,
        board: &CardBoard,
        holder: Holder,
        artifact: ArtifactRef,
        scope: HtmlReadScope,
        result: Page,
        in_view: bool,
    ) {
        // Gave way to an Open or to a busy reader: asked for again once the pane is quiet.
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
                board.failed_for(&holder, &artifact);
                return;
            }
            Err(error) => {
                tracing::debug!(%error, "card snapshot page could not be read");
                board.failed_for(&holder, &artifact);
                return;
            }
        };
        // Out of view by now: nothing is opened for it.
        if !in_view || self.pane_wants_the_reader() {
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
                board.making_for(&holder, &artifact);
                self.snapshots.stage = Stage::Making {
                    holder,
                    artifact,
                    tab,
                };
            }
            // A place is taken by pane tabs or an Open: this is not the card's failure.
            Err(Error::Full | Error::Busy | Error::Cancelled) => {}
            Err(error) => {
                tracing::debug!(%error, "card snapshot could not be started");
                if helper_lost(&error) {
                    self.snapshots.stopped = true;
                    board.unavailable_for(&holder, &artifact);
                } else {
                    board.failed_for(&holder, &artifact);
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

    fn reduce_snapshot(&mut self, holder: Holder, artifact: ArtifactRef, png: Vec<u8>) {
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
        if let Err(error) = spawned {
            *done.lock().unwrap() = Some(Err(error.to_string()));
        }
        self.snapshots.stage = Stage::Reducing {
            holder,
            artifact,
            done,
        };
    }

    fn may_start_snapshot(&self, ctx: &FeatureContext<'_>) -> bool {
        self.online
            && ctx.connected()
            && !ctx.reads_held()
            && !self.snapshots.stopped
            && !self.snapshots.held_back
    }

    /// Asks for the newest card in view that has no picture, no failure and no turn taken.
    fn start_snapshot(&mut self, ctx: &mut FeatureContext<'_>, board: &CardBoard) {
        if !self.may_start_snapshot(ctx) {
            return;
        }
        let selection = ctx.selection().clone();
        let candidates: Vec<ArtifactRef> = self.snapshots.wanted.iter().rev().cloned().collect();
        for artifact in candidates {
            if board.known(&artifact) || self.snapshots.is_deferred(&Holder::Selected, &artifact) {
                continue;
            }
            // Only the pages D opens: those of the conversation shown.
            if selection.project.as_ref() != Some(&artifact.project)
                || selection.thread.as_ref() != Some(&artifact.thread)
            {
                board.unavailable(&artifact);
                continue;
            }
            if self.read_for_card(ctx, board, Holder::Selected, artifact) {
                return;
            }
        }
    }

    /// [`Self::start_snapshot`] for the newest granted page the lane board drew.
    fn start_lane_snapshot(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        board: &CardBoard,
        pages: &[LanePage],
    ) {
        if !self.may_start_snapshot(ctx) {
            return;
        }
        for page in pages.iter().rev() {
            let holder = page.holder();
            if !self.granted(&holder, &page.artifact)
                || board.known_for(&holder, &page.artifact)
                || self.snapshots.is_deferred(&holder, &page.artifact)
            {
                continue;
            }
            if self.read_for_card(ctx, board, holder, page.artifact.clone()) {
                return;
            }
        }
    }

    /// Reads `artifact` for `holder`'s card. False when the next card may be tried.
    fn read_for_card(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        board: &CardBoard,
        holder: Holder,
        artifact: ArtifactRef,
    ) -> bool {
        if matches!(self.local, Local::Unconfigured) {
            board.unavailable_for(&holder, &artifact);
            return false;
        }
        if self.pane_wants_the_reader() {
            return true;
        }
        // Before the page is read: a read that finds no place would be repeated for nothing.
        match self.snapshot_room() {
            SnapshotRoom::Free => {}
            SnapshotRoom::Wait => return true,
            SnapshotRoom::Lost => {
                self.snapshots.stopped = true;
                board.unavailable_for(&holder, &artifact);
                return true;
            }
        }
        self.snapshots.next_request += 1;
        let request = self.snapshots.next_request;
        let scope = self.snapshot_scope(request);
        self.snapshots.stage = Stage::Reading {
            holder,
            artifact: artifact.clone(),
            scope,
        };
        ctx.snapshot_html(scope, artifact);
        true
    }
}
