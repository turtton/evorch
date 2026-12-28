//! Desktop feature of the `artifacts` area (Stage 16b, PR A): the artifacts of
//! the thread the conversation view shows, one opened for its text, its HTML
//! source or its image.
//!
//! * **List / Get.** The feature lists the selected project's and thread's
//!   artifacts page by page (a page is one query, the next page is asked for
//!   with the cursor of the last, up to [`MAX_LISTED`] rows) and asks `Get` for
//!   the artifact that is opened, so what is shown is what the core confirms for
//!   the reference it was given.
//! * **Text and HTML.** Read through `ReadContent` in the core's UTF-8 chunks
//!   (`text`), at most [`text::MAX_TEXT_BYTES`] (+ one chunk) are kept. HTML is
//!   shown as source only; nothing here runs it. Its preview is a reference
//!   handed to the browser feature ([`FeatureContext::open_preview`]).
//! * **Images.** Fetched with `start_data(DataSource::Artifact)` / `take_data`:
//!   the GUI never opens a stored path. The compressed size is bounded by the
//!   data plane; the decoded size by [`image`] (header check, allocation limit,
//!   one decode at a time, on a thread of its own). One finished image keeps its
//!   data slot until another artifact is opened or the selection changes, so a
//!   disconnect reaches it as `Cancelled` and drops decoded state and texture.
//! * **Card previews.** The conversation cards of image artifacts ask for a reduced picture
//!   (see [`preview`]); it uses the same data request and checks, one at a time, apart from
//!   the opened artifact.
//! * **What is dropped.** Every reply is matched by the tag of the request the
//!   feature currently waits for, and every request is forgotten when the
//!   selection changes ([`ArtifactsFeature::leave_scope`]) or a new snapshot
//!   replaces the projection ([`Feature::reset`]): a late reply for another
//!   thread, another artifact or an earlier read finds no tag and is dropped.
//! * **Why it failed** is told apart ([`problem::Problem`]): busy, denied,
//!   gone (the core answers deleted and wrong digest alike), a digest mismatch
//!   detected here, too large, unsupported, disconnected.
//!
//! * **When the list is read again.** When it is shown again, when a run of the thread stored an
//!   artifact ([`STORES_ARTIFACTS`]) and when the core says a listed one is gone. The rows stay
//!   until the new ones are complete ([`Reread`]), and changes that arrive while a read is under
//!   way ask once more after it.
//!
//! A read that failed is not made again by itself: a button asks again.
pub(super) mod image;
pub(super) mod preview;
pub(super) mod problem;
mod text;

use super::data::{DataNotice, DataPayload, DataSource};
use super::layout::{
    ListWindow, Tail, TailAction, following, list_area, list_tail, reveal_once, row_pitch,
};
use super::{
    Availability, Feature, FeatureContext, FeatureError, FeatureId, FeatureReply, Visibility,
};
use crate::core_client::transcript::artifacts::OpenArtifact;
use crate::theme::icons;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::palette;
use crate::theme::widgets::{
    accessible, compact_row, ghost, ghost_icon_button, reason_label, soft_frame, spinner,
};
use problem::Problem;
use text::TextBody;
use workbench_protocol::{
    conversation::ConversationEvent,
    events::UiEvent,
    handshake::Capability,
    ids::{ProjectId, ThreadId},
    namespaces::{
        artifacts::{ArtifactMetadata, ArtifactRef, ArtifactsQuery, ArtifactsReply},
        browser::data::{BlobStart, MAX_IMAGE_BLOB_BYTES, MediaType},
    },
    queries::{Query, QueryReply},
};

/// Rows asked for per page (the protocol allows up to `MAX_ARTIFACT_PAGE`).
const LIST_PAGE: u32 = 32;
/// Rows held for a thread; more are not asked for.
const MAX_LISTED: usize = 512;
/// The tool that stores an artifact for the thread; its committed call is the sign that the list
/// is out of date. The artifacts area itself announces nothing.
const STORES_ARTIFACTS: &str = "render_artifact";
const TEXT_VIEW_HEIGHT: f32 = 320.0;
const IMAGE_VIEW_HEIGHT: f32 = 480.0;

enum ListState {
    Loading,
    Ready,
    Failed(Problem),
}

/// What the opened artifact's body is.
enum Body {
    /// `Get` is in flight.
    Waiting,
    Text(TextView),
    Image(ImageView),
    Failed(Problem),
}

struct TextView {
    body: TextBody,
    /// The `ReadContent` in flight.
    read_tag: Option<u64>,
    /// A later chunk failed: what was read stays, reading stops.
    problem: Option<Problem>,
}

enum ImageView {
    /// Confirmed as an image: the data request is yet to be made.
    ToStart,
    /// Requested; the bytes are taken once the connection says they are ready.
    Receiving,
    Decoding,
    Shown {
        texture: egui::TextureHandle,
        size: [usize; 2],
    },
}

struct Open {
    /// Identifies this opening; a decode result for another one is dropped.
    serial: u64,
    reference: ArtifactRef,
    title: String,
    meta: Option<ArtifactMetadata>,
    meta_tag: Option<u64>,
    /// The data request (and, once complete, its held slot) of the image.
    data_tag: Option<u64>,
    body: Body,
}

/// The list read again from its first page, beside the rows on screen. The core orders the rows
/// by an id that says nothing about their age, so a new one can be on any page: as many rows as
/// were held are read before they replace the ones shown.
struct Reread {
    items: Vec<ArtifactMetadata>,
    /// The rows held when it began.
    upto: usize,
    /// The page to ask for next, once the last one was answered.
    next: Option<String>,
}

#[derive(Default)]
pub struct ArtifactsFeature {
    /// Tags of queries and data requests alike; never reused, not even across reset.
    next_tag: u64,
    serial: u64,
    scope: Option<(ProjectId, ThreadId)>,
    list: Option<ListState>,
    list_tag: Option<u64>,
    list_after: Option<String>,
    window: ListWindow,
    /// Whether the last pass drew the list: drawing it again reads it again.
    shown: bool,
    items: Vec<ArtifactMetadata>,
    next: Option<String>,
    /// The list on screen is out of date and is to be read again.
    outdated: bool,
    reread: Option<Reread>,
    /// The failure shown is of reading the list again, so asking again starts it over.
    reread_failed: bool,
    open: Option<Open>,
    /// Data slots to release at the next chance (a finished or abandoned image).
    to_cancel: Vec<u64>,
    /// At most one decode runs at a time, whichever opening it was for.
    job: Option<image::Job>,
    /// An artifact a conversation card asked to open, taken at the next pass: the thread's
    /// artifacts are asked for by the feature itself, never from the card's callback.
    requested: Option<(ArtifactRef, String)>,
    /// The pictures conversation cards show for image artifacts ([`preview`]).
    previews: preview::Previews,
}

enum Click {
    Retry,
    /// "Open in View": a page as a preview, an image as a tab of the View pane.
    OpenInView,
}

impl ArtifactsFeature {
    fn next_tag(&mut self) -> u64 {
        self.next_tag += 1;
        self.next_tag
    }

    fn query(&mut self, ctx: &mut FeatureContext<'_>, query: ArtifactsQuery) -> u64 {
        let tag = self.next_tag();
        ctx.query(tag, Query::Artifacts(query));
        tag
    }

    /// Forget everything shown for the thread that was selected: its rows, the
    /// opened artifact with its text, image and texture, and what was asked.
    fn leave_scope(&mut self) {
        self.requested = None;
        self.close_open();
        self.list = None;
        self.list_tag = None;
        self.list_after = None;
        self.items.clear();
        self.next = None;
        self.outdated = false;
        self.reread = None;
        self.reread_failed = false;
        self.window.reset();
    }

    fn close_open(&mut self) {
        if let Some(open) = self.open.take() {
            self.abandon_decode(open.serial);
            if let Some(tag) = open.data_tag {
                self.to_cancel.push(tag);
            }
        }
    }

    /// Nobody waits for the decode of this opening any more.
    fn abandon_decode(&mut self, serial: u64) {
        if let Some(job) = self.job.as_mut().filter(|job| job.serial == serial) {
            job.abandon();
        }
    }

    fn request_list(&mut self, ctx: &mut FeatureContext<'_>, append: bool) {
        let after = if append { self.next.clone() } else { None };
        if append && after.is_none() {
            return;
        }
        if !append {
            self.items.clear();
            self.next = None;
            self.outdated = false;
            self.window.reset();
        }
        self.ask_page(ctx, after);
        self.list = Some(ListState::Loading);
    }

    /// Reads the list again in place if it is out of date, one page at a time: nothing is asked
    /// while an answer is still on its way.
    fn keep_list(&mut self, ctx: &mut FeatureContext<'_>) {
        if self.list_tag.is_some() || self.list.is_none() {
            return;
        }
        if let Some(reread) = &mut self.reread {
            if let Some(after) = reread.next.take() {
                self.ask_page(ctx, Some(after));
            }
        } else if std::mem::take(&mut self.outdated) {
            self.reread = Some(Reread {
                items: Vec::new(),
                upto: self.items.len(),
                next: None,
            });
            self.ask_page(ctx, None);
        }
    }

    fn ask_page(&mut self, ctx: &mut FeatureContext<'_>, after: Option<String>) {
        let Some((project, thread)) = self.scope.clone() else {
            return;
        };
        self.list_after = after.clone();
        let tag = self.query(
            ctx,
            ArtifactsQuery::List {
                project,
                thread,
                after,
                limit: LIST_PAGE,
            },
        );
        self.list_tag = Some(tag);
    }

    /// Queues the opening of `reference` (a card's Open): nothing is sent from here. The next
    /// pass opens it as a selection of the list would be, if the selected thread is still its
    /// own, and drops it otherwise.
    pub fn request_open(&mut self, reference: ArtifactRef, title: String) {
        self.requested = Some((reference, title));
    }

    #[cfg(test)]
    pub(super) fn requested(&self) -> Option<&ArtifactRef> {
        self.requested.as_ref().map(|(reference, _)| reference)
    }

    fn start_requested(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some((reference, title)) = self.requested.take() else {
            return;
        };
        let ours = self
            .scope
            .as_ref()
            .is_some_and(|(p, t)| &reference.project == p && &reference.thread == t);
        if ours && reference.validate().is_ok() {
            self.open_artifact(ctx, reference, title);
        }
    }

    fn open_artifact(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        reference: ArtifactRef,
        title: String,
    ) {
        self.close_open();
        self.serial += 1;
        let tag = self.query(
            ctx,
            ArtifactsQuery::Get {
                artifact: reference.clone(),
            },
        );
        self.open = Some(Open {
            serial: self.serial,
            reference,
            title,
            meta: None,
            meta_tag: Some(tag),
            data_tag: None,
            body: Body::Waiting,
        });
    }

    fn list_arrived(&mut self, result: Result<QueryReply, FeatureError>) {
        let Some(scope) = self.scope.clone() else {
            return;
        };
        let (artifacts, next) = match result {
            Ok(QueryReply::Artifacts(ArtifactsReply::List { artifacts, next })) => {
                (artifacts, next)
            }
            other => {
                // The rows of a read that was not completed are dropped; the ones shown stay.
                self.reread_failed = self.reread.take().is_some();
                self.list = Some(ListState::Failed(match other {
                    Err(error) => Problem::from_error(&error),
                    Ok(_) => Problem::Other("Unexpected reply from the core".to_owned()),
                }));
                return;
            }
        };
        let items = match &mut self.reread {
            Some(reread) => &mut reread.items,
            None => &mut self.items,
        };
        for item in artifacts {
            let ours = item.reference.project == scope.0 && item.reference.thread == scope.1;
            let known = items
                .iter()
                .any(|held| held.reference.artifact_id == item.reference.artifact_id);
            if ours && !known && items.len() < MAX_LISTED {
                items.push(item);
            }
        }
        // A cursor that does not move on would page forever.
        let next = next.filter(|n| items.len() < MAX_LISTED && self.list_after.as_ref() != Some(n));
        if let Some(mut reread) = self.reread.take() {
            if reread.items.len() < reread.upto && next.is_some() {
                reread.next = next;
                self.reread = Some(reread);
                return;
            }
            self.items = reread.items;
        }
        self.next = next;
        self.reread_failed = false;
        self.list = Some(ListState::Ready);
    }

    fn meta_arrived(&mut self, result: Result<QueryReply, FeatureError>) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        open.meta_tag = None;
        open.body = match result {
            Err(error) => {
                let problem = Problem::from_error(&error);
                self.outdated |= matches!(problem, Problem::Gone);
                Body::Failed(problem)
            }
            Ok(QueryReply::Artifacts(ArtifactsReply::Metadata(meta))) => {
                if meta.reference != open.reference {
                    Body::Failed(Problem::DigestMismatch)
                } else {
                    let body = body_for(&meta);
                    open.meta = Some(meta);
                    body
                }
            }
            Ok(_) => Body::Failed(Problem::Other("Unexpected reply from the core".to_owned())),
        };
    }

    fn chunk_arrived(&mut self, result: Result<QueryReply, FeatureError>) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let Body::Text(view) = &mut open.body else {
            return;
        };
        view.read_tag = None;
        match result {
            Err(error) => view.problem = Some(Problem::from_error(&error)),
            Ok(QueryReply::Artifacts(ArtifactsReply::Content {
                artifact,
                offset,
                text,
                eof,
            })) => {
                if artifact != open.reference {
                    open.body = Body::Failed(Problem::DigestMismatch);
                    return;
                }
                if let Err(error) = view.body.append(offset, &text, eof) {
                    let why = match error {
                        text::AppendError::Gap => "The read position does not match",
                        text::AppendError::NoProgress => "The read is not progressing",
                    };
                    view.problem = Some(Problem::Other(why.to_owned()));
                }
            }
            Ok(_) => {
                view.problem = Some(Problem::Other("Unexpected reply from the core".to_owned()))
            }
        }
    }

    /// A finished decode, for the opening it was started for and only if that
    /// opening still waits for it.
    fn decoded(
        &mut self,
        egui_ctx: &egui::Context,
        serial: u64,
        result: Result<egui::ColorImage, image::ImageProblem>,
    ) {
        let Some(open) = self
            .open
            .as_mut()
            .filter(|o| o.serial == serial && matches!(o.body, Body::Image(ImageView::Decoding)))
        else {
            return;
        };
        match result {
            Ok(color) => {
                let size = color.resolution();
                let texture = egui_ctx.load_texture(
                    format!("artifact-{serial}"),
                    color,
                    egui::TextureOptions::LINEAR,
                );
                open.body = Body::Image(ImageView::Shown { texture, size });
            }
            Err(failure) => {
                if let Some(tag) = open.data_tag.take() {
                    self.to_cancel.push(tag);
                }
                open.body = Body::Failed(match failure {
                    image::ImageProblem::TooLarge(why) => Problem::TooLarge(why),
                    image::ImageProblem::Decode(why) => {
                        Problem::Other(format!("the image could not be decoded ({why})"))
                    }
                });
            }
        }
    }

    /// Follow the selection: another thread's state is dropped, never shown.
    fn enter_scope(&mut self, ctx: &FeatureContext<'_>) {
        let selection = ctx.selection();
        let scope = selection.project.clone().zip(selection.thread.clone());
        if scope != self.scope {
            self.leave_scope();
            self.scope = scope;
        }
    }

    fn flush(&mut self, ctx: &mut FeatureContext<'_>) {
        for tag in self.to_cancel.drain(..) {
            ctx.cancel_data(tag);
        }
    }

    /// The work a frame owes the opened artifact: the next chunk, the data
    /// request, the bytes that arrived, the decode that finished.
    fn pump(&mut self, egui_ctx: &egui::Context, ctx: &mut FeatureContext<'_>) {
        if let Some(job) = &self.job {
            match job.poll() {
                Some(result) => {
                    let serial = job.serial;
                    self.job = None;
                    self.decoded(egui_ctx, serial, result);
                }
                // An abandoned decode that has ended frees the way for the next one.
                None if job.abandoned() && job.finished() => self.job = None,
                None => {}
            }
        }
        enum Step {
            Read(u64),
            Start,
            Take(u64),
        }
        let step = match self.open.as_ref() {
            Some(Open {
                reference,
                body: Body::Text(view),
                ..
            }) if view.read_tag.is_none() && view.problem.is_none() && view.body.wants_more() => {
                Some((Step::Read(view.body.len() as u64), Some(reference.clone())))
            }
            Some(Open {
                body: Body::Image(ImageView::ToStart),
                ..
            }) => Some((Step::Start, None)),
            Some(Open {
                data_tag: Some(tag),
                body: Body::Image(ImageView::Receiving),
                ..
            }) if self.job.is_none() => Some((Step::Take(*tag), None)),
            _ => None,
        };
        // The next chunk and the binding of the bytes are reads the artifact asks for by itself;
        // the install closes it, so they are not made from the cut that is going away.
        let held = ctx.reads_held();
        match step {
            Some((Step::Read(offset), Some(artifact))) if !held => {
                let tag = self.query(
                    ctx,
                    ArtifactsQuery::ReadContent {
                        artifact,
                        offset,
                        max_bytes: text::CHUNK_BYTES,
                    },
                );
                if let Some(Open {
                    body: Body::Text(view),
                    ..
                }) = self.open.as_mut()
                {
                    view.read_tag = Some(tag);
                }
            }
            Some((Step::Start, _)) if !held => {
                let tag = self.next_tag();
                if let Some(open) = self.open.as_mut() {
                    ctx.start_data(tag, DataSource::Artifact(open.reference.clone()));
                    open.data_tag = Some(tag);
                    open.body = Body::Image(ImageView::Receiving);
                }
            }
            Some((Step::Take(tag), _)) => {
                let Some(payload) = ctx.take_data(tag) else {
                    return;
                };
                let Some(open) = self.open.as_mut() else {
                    return;
                };
                match accept_blob(payload, &open.reference, open.meta.as_ref()) {
                    Ok((bytes, media)) => {
                        self.job = Some(image::Job::spawn(
                            open.serial,
                            bytes,
                            media,
                            egui_ctx.clone(),
                        ));
                        open.body = Body::Image(ImageView::Decoding);
                    }
                    Err(problem) => {
                        open.data_tag = None;
                        open.body = Body::Failed(problem);
                        self.to_cancel.push(tag);
                    }
                }
            }
            _ => {}
        }
    }

    fn draw_list(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        const RETRY: &str = "Retry loading artifacts";
        ui.label(medium(icons::with_icon(
            icons::IMAGES,
            format!("Artifacts ({})", self.items.len()),
        )));
        let mut retry = false;
        match &self.list {
            Some(ListState::Loading) if self.items.is_empty() => loading(ui, "Loading…"),
            Some(ListState::Failed(problem)) if self.items.is_empty() && self.next.is_none() => {
                reason_label(ui, palette().ERROR_FG, problem.line());
                retry = ui.add(ghost(RETRY)).clicked();
            }
            Some(ListState::Ready) if self.items.is_empty() => {
                ui.label(muted("This thread has no artifacts."));
            }
            _ => {}
        }
        if self.open.is_none() {
            ui.label(muted("Select an artifact to show its content."));
        }
        let open_id = self.open.as_ref().map(|o| o.reference.artifact_id.clone());
        let ready = matches!(self.list, Some(ListState::Ready));
        let failure = match &self.list {
            Some(ListState::Failed(problem)) if !self.items.is_empty() || self.next.is_some() => {
                Some(problem.line())
            }
            _ => None,
        };
        let capped = self.items.len() >= MAX_LISTED && self.next.is_none();
        let pitch = row_pitch(ui, 1);
        let shown = self.window.visible(self.items.len(), pitch);
        let mut chosen = None;
        let mut action = TailAction::None;
        let follows: &[&str] = if self.open.is_some() {
            &["artifacts-detail"]
        } else {
            &[]
        };
        list_area(
            ui,
            "artifacts-list",
            follows,
            Some(&mut self.window),
            |ui| {
                for item in &self.items[..shown] {
                    let selected = open_id.as_deref() == Some(item.reference.artifact_id.as_str());
                    ui.push_id(item.reference.artifact_id.as_str(), |ui| {
                        compact_row(ui, selected, |ui| {
                            let title =
                                medium(icons::with_icon(media_icon(&item.media_type), &item.title));
                            let response = ui.add(egui::Button::new(title).frame(false));
                            accessible(
                                &response,
                                &format!(
                                    "{}  ({}, {} B)",
                                    item.title, item.media_type, item.byte_len
                                ),
                            );
                            ui.label(muted(format!(
                                "{} · {}",
                                item.media_type,
                                size_text(item.byte_len)
                            )));
                            if response.clicked() {
                                chosen = Some(item.clone());
                            }
                        });
                    });
                }
                let max_listed = format!("Showing the first {MAX_LISTED} artifacts.");
                action = list_tail(
                    ui,
                    &Tail {
                        unshown: shown < self.items.len(),
                        more: self.next.is_some() && ready && self.reread.is_none(),
                        reading: matches!(self.list, Some(ListState::Loading))
                            && !self.items.is_empty(),
                        failure: failure.as_deref(),
                        finished: ready && !self.items.is_empty(),
                        end_note: capped.then_some(max_listed.as_str()),
                        retry: RETRY,
                    },
                );
            },
        );
        match action {
            TailAction::Reveal => self.window.reveal(pitch),
            TailAction::Next if !ctx.reads_held() => self.request_list(ctx, true),
            TailAction::Next => {}
            TailAction::Retry => retry = true,
            TailAction::None => {}
        }
        // One read at a time: a read that is already on its way answers the press.
        if retry && self.list_tag.is_none() {
            if self.reread_failed {
                self.outdated = true;
                self.keep_list(ctx);
            } else {
                self.request_list(ctx, self.next.is_some());
            }
        }
        if let Some(item) = chosen {
            self.open_artifact(ctx, item.reference, item.title);
        }
    }

    fn draw_open(&mut self, ui: &mut egui::Ui) -> Option<Click> {
        let serial = self.serial;
        let open = self.open.as_mut()?;
        let top = ui.cursor().min;
        reveal_once(
            ui,
            "artifacts-detail",
            serial,
            egui::Rect::from_min_size(top, egui::vec2(1.0, ui.spacing().interact_size.y)),
        );
        soft_frame(palette().SURFACE)
            .show(ui, |ui| draw_body(ui, open))
            .inner
    }

    fn apply(&mut self, ctx: &mut FeatureContext<'_>, click: Click) {
        let Some(open) = self.open.as_ref() else {
            return;
        };
        match click {
            Click::Retry => {
                let (reference, title) = (open.reference.clone(), open.title.clone());
                self.open_artifact(ctx, reference, title);
            }
            Click::OpenInView => {
                // Only a reference the core confirmed for this thread leaves.
                let confirmed = open.meta.as_ref().filter(|m| m.reference == open.reference);
                let ours = self.scope.as_ref().is_some_and(|(p, t)| {
                    &open.reference.project == p && &open.reference.thread == t
                });
                if let Some(meta) = confirmed
                    && ours
                    && open.reference.validate().is_ok()
                {
                    if meta.media_type == "text/html" {
                        ctx.open_preview(open.reference.clone());
                    } else {
                        ctx.open_image(OpenArtifact {
                            reference: open.reference.clone(),
                            title: meta.title.clone(),
                            media_type: meta.media_type.clone(),
                        });
                    }
                }
            }
        }
    }
}

fn draw_body(ui: &mut egui::Ui, open: &Open) -> Option<Click> {
    let title = open
        .meta
        .as_ref()
        .map_or(open.title.as_str(), |m| m.title.as_str());
    ui.label(medium(title).color(palette().TEXT));
    let mut click = None;
    let error_color = palette().ERROR_FG;
    let html = open
        .meta
        .as_ref()
        .is_some_and(|m| m.media_type == "text/html");
    // The Web has no View to open an image in, as it has no preview to open a page in.
    if matches!(open.body, Body::Image(_))
        && !crate::core_client::web_shell::is_web(ui.ctx())
        && open_in_view_button(ui).clicked()
    {
        click = Some(Click::OpenInView);
    }
    match &open.body {
        Body::Waiting => loading(ui, "Checking…"),
        Body::Failed(problem) => {
            reason_label(ui, error_color, problem.line());
            if problem.can_retry() && ui.add(ghost("Retry")).clicked() {
                click = Some(Click::Retry);
            }
        }
        Body::Text(view) => {
            if html {
                ui.horizontal_wrapped(|ui| {
                    ui.label(muted("Showing the HTML source; it is not run here."));
                    // The Web has no preview to open.
                    if !crate::core_client::web_shell::is_web(ui.ctx())
                        && open_in_view_button(ui).clicked()
                    {
                        click = Some(Click::OpenInView);
                    }
                });
            }
            draw_text(ui, &view.body);
            if view.read_tag.is_some() {
                loading(ui, "Loading…");
            }
            if view.body.capped() {
                ui.label(muted(format!(
                    "Showing the first {} KiB.",
                    text::MAX_TEXT_BYTES / 1024
                )));
            }
            if let Some(problem) = &view.problem {
                reason_label(ui, error_color, problem.line());
                if problem.can_retry() && ui.add(ghost("Retry")).clicked() {
                    click = Some(Click::Retry);
                }
            }
        }
        Body::Image(ImageView::Shown { texture, size }) => {
            let source = egui::load::SizedTexture::new(
                texture.id(),
                egui::vec2(size[0] as f32, size[1] as f32),
            );
            ui.add(
                egui::Image::new(source)
                    .max_size(egui::vec2(ui.available_width(), IMAGE_VIEW_HEIGHT))
                    .maintain_aspect_ratio(true),
            );
        }
        Body::Image(ImageView::Decoding) => loading(ui, "Decoding the image…"),
        Body::Image(_) => loading(ui, "Loading preview…"),
    }
    click
}

fn open_in_view_button(ui: &mut egui::Ui) -> egui::Response {
    ghost_icon_button(
        ui,
        crate::core_client::shell::feature_icon(FeatureId::Browser),
        "Open in View",
    )
}

fn loading(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        spinner(ui);
        ui.label(muted(text));
    });
}

fn media_icon(media_type: &str) -> &'static str {
    match media_type {
        "text/html" => icons::FILE_HTML,
        "text/plain" => icons::FILE_TEXT,
        _ => icons::IMAGE,
    }
}

pub(super) fn size_text(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * KIB;
    match bytes {
        b if b >= MIB => format!("{:.1} MiB", b as f64 / MIB as f64),
        b if b >= KIB => format!("{:.1} KiB", b as f64 / KIB as f64),
        b => format!("{b} B"),
    }
}

/// The body an artifact of this kind gets once the core confirmed its metadata.
fn body_for(meta: &ArtifactMetadata) -> Body {
    match meta.media_type.as_str() {
        "text/html" | "text/plain" => Body::Text(TextView {
            body: TextBody::default(),
            read_tag: None,
            problem: None,
        }),
        other => match MediaType::from_mime(other) {
            Some(_) if meta.byte_len == 0 || meta.byte_len > MAX_IMAGE_BLOB_BYTES => {
                Body::Failed(Problem::TooLarge(format!(
                    "{} bytes (limit {} MiB)",
                    meta.byte_len,
                    MAX_IMAGE_BLOB_BYTES / (1024 * 1024)
                )))
            }
            Some(_) => Body::Image(ImageView::ToStart),
            None => Body::Failed(Problem::Unsupported(other.to_owned())),
        },
    }
}

/// The compressed bytes of what arrived for the image asked for: they must be a
/// blob of that artifact (digest, size, type) or nothing is decoded.
pub(super) fn accept_blob(
    payload: DataPayload,
    reference: &ArtifactRef,
    meta: Option<&ArtifactMetadata>,
) -> Result<(Vec<u8>, MediaType), Problem> {
    let DataPayload::Blob(blob) = payload else {
        return Err(Problem::Other("Unexpected data from the core".to_owned()));
    };
    let digest =
        BlobStart::artifact_digest(&reference.digest).map_err(|_| Problem::DigestMismatch)?;
    let start = &blob.start;
    if start.digest != digest || start.total_bytes != blob.bytes.len() as u64 {
        return Err(Problem::DigestMismatch);
    }
    if let Some(meta) = meta
        && (meta.byte_len != start.total_bytes || meta.media_type != start.media_type.mime())
    {
        return Err(Problem::DigestMismatch);
    }
    Ok((blob.bytes, start.media_type))
}

fn draw_text(ui: &mut egui::Ui, body: &TextBody) {
    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
    egui::ScrollArea::both()
        .id_salt("artifacts-text")
        .max_height(TEXT_VIEW_HEIGHT)
        .auto_shrink([false, true])
        .show_rows(ui, row_height, body.line_count(), |ui, rows| {
            for index in rows {
                let (line, cut) = body.line(index);
                let shown = if cut {
                    format!("{line}…")
                } else {
                    line.to_owned()
                };
                ui.add(
                    egui::Label::new(egui::RichText::new(shown).monospace())
                        .wrap_mode(egui::TextWrapMode::Extend),
                );
            }
        });
}

impl Feature for ArtifactsFeature {
    fn id(&self) -> FeatureId {
        FeatureId::Artifacts
    }

    fn title(&self) -> &'static str {
        "Artifacts"
    }

    fn as_artifacts_mut(&mut self) -> Option<&mut ArtifactsFeature> {
        Some(self)
    }

    fn availability(&self) -> Availability {
        // List/Get/ReadContent are queries; binding an image's bytes is a command.
        Availability::Implemented {
            required: &[Capability::Queries, Capability::Commands],
        }
    }

    /// A new snapshot: the data requests are void (the shared actor dropped
    /// them), so nothing decoded or held for a thread is kept. The selection is
    /// read again at the next frame and the list asked for again.
    fn reset(&mut self) {
        self.leave_scope();
        self.previews.reset();
        self.to_cancel.clear();
        self.scope = None;
    }

    /// The control session is gone and the shared actor dropped every data request:
    /// nothing read, decoded or held for the thread stays (the text included), and
    /// what was queued to cancel is void. Late replies find no tag and are dropped.
    /// Only invalidation, no I/O, as the connection calls this at once. The queries
    /// are reads, so no tag has an outcome to reconcile.
    fn disconnected(&mut self) {
        self.reset();
    }

    /// The project or thread changed (or this is the first pass): the old thread's
    /// body, texture and data slot go now, whether or not the panel is drawn. The
    /// cancel of the slot is queued here and sent by `maintain`.
    fn selection_changed(&mut self, ctx: &mut FeatureContext<'_>) {
        self.enter_scope(ctx);
    }

    /// Every pass, collapsed, minimized or disconnected too: queued cancels go out.
    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        self.enter_scope(ctx);
        let shown = visibility.is_visible();
        if shown
            && !self.shown
            && matches!(self.list, Some(ListState::Ready | ListState::Failed(_)))
        {
            // What the thread produced while the list was out of sight is read once it is
            // back, from the first page. An opened artifact stays as it is, so its content is
            // not fetched again; a list still being read, and a first read or a new scope,
            // already ask.
            self.outdated |= self.list_tag.is_none();
        }
        self.shown = shown;
        self.start_requested(ctx);
        self.pump_previews(ctx, visibility.available);
        self.flush(ctx);
    }

    fn listens_to(&self, namespace: &str) -> bool {
        matches!(namespace, "artifacts" | "conversation")
    }

    /// A run of the thread stored an artifact: the list is read again when it is drawn.
    fn event(&mut self, event: &UiEvent) {
        let UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) = event else {
            return;
        };
        let stored = message
            .tool
            .as_ref()
            .is_some_and(|tool| tool.tool_name == STORES_ARTIFACTS);
        self.outdated |= stored
            && self
                .scope
                .as_ref()
                .is_some_and(|(_, thread)| *thread == message.thread);
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        let FeatureReply::Query(result) = reply else {
            return;
        };
        if self.list_tag == Some(tag) {
            self.list_tag = None;
            self.list_arrived(result);
        } else if self.open.as_ref().is_some_and(|o| o.meta_tag == Some(tag)) {
            self.meta_arrived(result);
        } else if self
            .open
            .as_ref()
            .is_some_and(|o| matches!(&o.body, Body::Text(view) if view.read_tag == Some(tag)))
        {
            self.chunk_arrived(result);
        }
    }

    fn data(&mut self, tag: u64, notice: DataNotice) {
        if self.preview_notice(tag, &notice) {
            return;
        }
        let Some(open) = self.open.as_mut().filter(|o| o.data_tag == Some(tag)) else {
            return;
        };
        let serial = open.serial;
        let lost = match notice {
            // Ready is acted on at the next frame (take); the rest is bookkeeping.
            DataNotice::Started | DataNotice::Ready | DataNotice::Completed => return,
            DataNotice::Cancelled => Problem::Disconnected,
            DataNotice::Failed(error) => Problem::from_error(&error),
        };
        // The slot is gone with a failure or a cancellation: drop what was decoded.
        open.data_tag = None;
        open.body = Body::Failed(lost);
        self.abandon_decode(serial);
    }

    fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        self.enter_scope(ctx);
        self.flush(ctx);
        if self.scope.is_none() {
            ui.label(muted(
                "Select a project and a thread to show their artifacts.",
            ));
            return;
        }
        if !ctx.reads_held() {
            if self.list.is_none() {
                self.request_list(ctx, false);
            }
            self.keep_list(ctx);
        }
        self.pump(&ui.ctx().clone(), ctx);
        self.draw_list(ui, ctx);
        if self.open.is_some() {
            let click = following(ui, "artifacts-detail", |ui| {
                ui.separator();
                self.draw_open(ui)
            });
            if let Some(click) = click {
                self.apply(ctx, click);
            }
        }
        self.flush(ctx);
    }
}

#[cfg(test)]
mod tests;
