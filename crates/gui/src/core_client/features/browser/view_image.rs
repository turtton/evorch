//! Images as tabs of the View pane: an image artifact opened from a card or from the Artifacts
//! pane is read through the data plane by reference, checked against its digest, decoded
//! under the Artifacts pane's limits on a thread of its own, and shown fitted to the pane or
//! at a zoom the person chose.
//!
//! * One image is read and decoded at a time, and at most [`MAX_IMAGES`] tabs are open. The
//!   slot of the data request is released as soon as its bytes are taken.
//! * A texture is uploaded once per image, on the GUI thread, and is never larger than the
//!   device allows (a larger picture is reduced in the decoding thread); the original size is
//!   kept apart, so 100% is one image pixel per point.
//! * A new snapshot (`reset`) or a disconnect ends what was read for the old session: nothing
//!   decoded or held stays, and a person opens the tab again. A change of the selection
//!   removes the tabs. A late result finds no tab in the stage that waits for it and is dropped.
use std::collections::VecDeque;

use egui::{
    Context, Rect, Sense, TextureHandle, TextureOptions, Ui, Vec2, load::SizedTexture, vec2,
};

use super::{LOST_CONNECTION, LOST_STALE_OPEN, UiRequest, external, preview::PreviewId};
use crate::core_client::{
    features::{
        FeatureContext,
        artifacts::{
            accept_blob,
            image::{self as decoding, ImageProblem, Job},
            preview::reduce_within,
            problem::Problem,
            size_text,
        },
        data::{DataNotice, DataPayload, DataSource},
    },
    transcript::artifacts::OpenArtifact,
};
use crate::theme::{
    icons,
    text::muted,
    tokens::palette,
    widgets::{accessible, ghost, icon_button, labeled, reason_label},
};
use workbench_protocol::namespaces::browser::data::MediaType;

/// Image tabs open at once (a decoded picture is at most 33 MB of texture).
pub(super) const MAX_IMAGES: usize = 4;
/// Images waiting for a later render; the newest are kept.
const MAX_QUEUED: usize = 8;
const IMAGE_RELOADED: &str = "The core's state was reloaded. Open it again.";
/// The least side of the area an image is fitted to: only a guard against dividing by zero,
/// since an image has no renderer viewport to keep.
const IMAGE_MIN_SIDE: f32 = 1.0;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.0;
const ZOOM_STEP: f32 = 1.25;
const BUSY: &str = "The core is busy. Open it again in a moment.";
/// The button of a shown image's tool row that hands it to the system's program for it.
const DEFAULT_APP_LABEL: &str = "Open in default app";

pub(super) enum Stage {
    Waiting,
    Receiving {
        tag: u64,
    },
    Decoding {
        info: String,
    },
    Shown {
        texture: TextureHandle,
        /// The size of the image as stored; the texture may be a reduced copy.
        original: Vec2,
        info: String,
    },
    /// Gone with the session or the connection, or a failure a new try may get past: the tab
    /// offers Open again.
    Lost(String),
    /// A failure another try would not get past.
    Failed(String),
}

pub(super) struct ImageTab {
    pub id: PreviewId,
    pub open: OpenArtifact,
    pub stage: Stage,
    /// The scale chosen, or none while the image is fitted to the pane.
    zoom: Option<f32>,
    /// Where the area was scrolled to when it was last drawn.
    pub offset: Vec2,
    /// Changes whenever the scroll position is set by the zoom: the area then starts from a
    /// state of its own, since one that remembers the bounds of the old scale springs back
    /// from an offset beyond them.
    scrolled: u32,
}

impl ImageTab {
    fn new(id: PreviewId, open: OpenArtifact) -> Self {
        Self {
            id,
            open,
            stage: Stage::Waiting,
            zoom: None,
            offset: Vec2::ZERO,
            scrolled: 0,
        }
    }

    fn fit_again(&mut self) {
        self.zoom = None;
        self.offset = Vec2::ZERO;
    }
}

#[derive(Default)]
pub(super) struct Images {
    pub tabs: Vec<ImageTab>,
    queue: VecDeque<OpenArtifact>,
    /// The decode in work (or abandoned and not ended yet: no new one starts beside it).
    job: Option<(PreviewId, Job)>,
    /// Tags of the data requests of this feature's images: never reused, and below the
    /// observation's.
    next_tag: u64,
    /// Slots to release at the next chance.
    to_cancel: Vec<u64>,
    egui: Option<Context>,
    #[cfg(test)]
    gate: Option<std::sync::mpsc::Receiver<()>>,
}

/// How a failure is shown: a tab that a new try may repair offers Open again.
fn stage_for(problem: Problem) -> Stage {
    let line = match &problem {
        Problem::Busy(_) if problem.can_retry() => BUSY.to_owned(),
        Problem::Busy(_) => "The core is busy.".to_owned(),
        other => other.line(),
    };
    if problem.can_retry() {
        Stage::Lost(line)
    } else {
        Stage::Failed(line)
    }
}

impl Images {
    /// An Open that came through `open_in_view`: nothing is read from here.
    pub(super) fn request(&mut self, open: OpenArtifact) {
        if self
            .queue
            .iter()
            .any(|queued| queued.reference == open.reference)
        {
            return;
        }
        if self.queue.len() >= MAX_QUEUED {
            self.queue.pop_front();
        }
        self.queue.push_back(open);
    }

    pub(super) fn has_requests(&self) -> bool {
        !self.queue.is_empty()
    }

    /// The requests that came through [`Self::request`] become tabs, and the last is selected.
    pub(super) fn accept(
        &mut self,
        next_preview: &mut PreviewId,
        selected: &mut Option<PreviewId>,
        notice: &mut Option<String>,
    ) {
        while let Some(open) = self.queue.pop_front() {
            if let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|tab| tab.open.reference == open.reference)
            {
                *selected = Some(tab.id);
                tab.fit_again();
                if matches!(tab.stage, Stage::Lost(_)) {
                    tab.stage = Stage::Waiting;
                }
                continue;
            }
            if self.tabs.len() >= MAX_IMAGES {
                *notice = Some(format!(
                    "Up to {MAX_IMAGES} images can be open at once. Close one, then open this again."
                ));
                continue;
            }
            *next_preview += 1;
            self.tabs.push(ImageTab::new(*next_preview, open));
            *selected = Some(*next_preview);
        }
    }

    pub(super) fn contains(&self, id: PreviewId) -> bool {
        self.tabs.iter().any(|tab| tab.id == id)
    }

    /// The tab of `id` leaves: the slot it holds is released and its decode is not waited for.
    pub(super) fn close(&mut self, id: PreviewId) {
        let Some(at) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let tab = self.tabs.remove(at);
        if let Stage::Receiving { tag } = tab.stage {
            self.to_cancel.push(tag);
        }
        self.abandon_job(Some(id));
    }

    /// Open again, on a tab that is lost.
    pub(super) fn reopen(&mut self, id: PreviewId) -> bool {
        match self.tabs.iter_mut().find(|tab| tab.id == id) {
            Some(tab) => {
                if matches!(tab.stage, Stage::Lost(_)) {
                    tab.fit_again();
                    tab.stage = Stage::Waiting;
                }
                true
            }
            None => false,
        }
    }

    fn abandon_job(&mut self, only: Option<PreviewId>) {
        if let Some((id, job)) = self.job.as_mut()
            && only.is_none_or(|only| only == *id)
        {
            job.abandon();
        }
    }

    fn end_all(&mut self, why: &str) {
        self.abandon_job(None);
        for tab in &mut self.tabs {
            if !matches!(tab.stage, Stage::Failed(_)) {
                tab.stage = Stage::Lost(why.to_owned());
            }
        }
    }

    /// A new snapshot: the data requests are void (the actor dropped them, so there is
    /// nothing to cancel), and nothing decoded for the old session is kept.
    pub(super) fn reset(&mut self) {
        self.queue.clear();
        self.to_cancel.clear();
        self.end_all(IMAGE_RELOADED);
    }

    /// The connection ended.
    pub(super) fn disconnected(&mut self) {
        self.queue.clear();
        self.to_cancel.clear();
        self.end_all(LOST_CONNECTION);
    }

    /// Another conversation: its tabs and requests go.
    pub(super) fn clear(&mut self) {
        self.queue.clear();
        self.abandon_job(None);
        for tab in self.tabs.drain(..) {
            if let Stage::Receiving { tag } = tab.stage {
                self.to_cancel.push(tag);
            }
        }
    }

    /// The signal of a data request: recorded only, the bytes are taken by `pump`. True when
    /// the tag is one of the images'.
    pub(super) fn notice(&mut self, tag: u64, notice: &DataNotice) -> bool {
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| matches!(tab.stage, Stage::Receiving { tag: waited } if waited == tag))
        else {
            return false;
        };
        match notice {
            DataNotice::Started | DataNotice::Ready | DataNotice::Completed => {
                if let Some(egui) = &self.egui {
                    egui.request_repaint();
                }
            }
            // The slot is gone with it.
            DataNotice::Cancelled => tab.stage = stage_for(Problem::Disconnected),
            DataNotice::Failed(error) => tab.stage = stage_for(Problem::from_error(error)),
        }
        true
    }

    /// The slots to release go out.
    pub(super) fn flush(&mut self, ctx: &mut FeatureContext<'_>) {
        for tag in self.to_cancel.drain(..) {
            ctx.cancel_data(tag);
        }
    }

    /// The work a pass owes the images: the decode that finished, the bytes that arrived, the
    /// next image to ask for.
    pub(super) fn pump(&mut self, ctx: &mut FeatureContext<'_>, egui_ctx: &Context, online: bool) {
        self.egui = Some(egui_ctx.clone());
        self.finish_job(egui_ctx);
        let receiving = self
            .tabs
            .iter()
            .enumerate()
            .find_map(|(at, tab)| match &tab.stage {
                Stage::Receiving { tag } => Some((at, *tag)),
                _ => None,
            });
        if self.job.is_none()
            && let Some((at, tag)) = receiving
            && let Some(payload) = ctx.take_data(tag)
        {
            // The bytes are here: the slot is not needed for the decode.
            self.to_cancel.push(tag);
            self.bytes_arrived(at, payload, egui_ctx);
        }
        let busy = self.job.is_some()
            || self
                .tabs
                .iter()
                .any(|tab| matches!(tab.stage, Stage::Receiving { .. } | Stage::Decoding { .. }));
        if busy || !online || !ctx.connected() || ctx.reads_held() {
            return;
        }
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| matches!(tab.stage, Stage::Waiting))
        else {
            return;
        };
        let selection = ctx.selection();
        let reference = &tab.open.reference;
        if selection.project.as_ref() != Some(&reference.project)
            || selection.thread.as_ref() != Some(&reference.thread)
            || reference.validate().is_err()
        {
            tab.stage = Stage::Lost(LOST_STALE_OPEN.to_owned());
            return;
        }
        self.next_tag += 1;
        let tag = self.next_tag;
        debug_assert!(tag < external::TAG_BASE);
        ctx.start_data(tag, DataSource::Artifact(reference.clone()));
        tab.stage = Stage::Receiving { tag };
    }

    fn finish_job(&mut self, egui_ctx: &Context) {
        let Some((id, job)) = &self.job else { return };
        match job.poll() {
            Some(result) => {
                let id = *id;
                self.job = None;
                self.decoded(egui_ctx, id, result);
            }
            // An abandoned decode that has ended frees the way for the next one.
            None if job.abandoned() && job.finished() => self.job = None,
            None => {}
        }
    }

    /// A finished decode, for the tab that waits for it and no other.
    fn decoded(
        &mut self,
        egui_ctx: &Context,
        id: PreviewId,
        result: Result<egui::ColorImage, ImageProblem>,
    ) {
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id == id && matches!(tab.stage, Stage::Decoding { .. }))
        else {
            return;
        };
        let info = match &mut tab.stage {
            Stage::Decoding { info } => std::mem::take(info),
            _ => return,
        };
        tab.stage = match result {
            Ok(color) => {
                let original = color.source_size();
                let texture = egui_ctx.load_texture(
                    format!("view-image-{id}"),
                    color,
                    TextureOptions::LINEAR,
                );
                Stage::Shown {
                    texture,
                    original,
                    info,
                }
            }
            Err(ImageProblem::TooLarge(why)) => stage_for(Problem::TooLarge(why)),
            Err(ImageProblem::Decode(why)) => {
                Stage::Failed(format!("The image could not be decoded ({why})"))
            }
        };
    }

    /// The bytes of the tab at `at`: they must be a blob of that artifact (digest, size and
    /// type) or nothing is decoded.
    fn bytes_arrived(&mut self, at: usize, payload: DataPayload, egui_ctx: &Context) {
        let Some(tab) = self.tabs.get_mut(at) else {
            return;
        };
        match verified_image(payload, &tab.open) {
            Ok((bytes, media)) => {
                let info = format!("{} · {}", media.mime(), size_text(bytes.len() as u64));
                let side = egui_ctx.input(|input| input.max_texture_side).max(1);
                #[cfg(test)]
                let gate = self.gate.take();
                let job = Job::spawn_with(tab.id, egui_ctx.clone(), move || {
                    #[cfg(test)]
                    if let Some(gate) = gate {
                        let _ = gate.recv();
                    }
                    decoding::decode(&bytes, media).map(|picture| {
                        let [width, height] = picture.resolution();
                        reduce_within(picture, side, side)
                            .with_source_size(vec2(width as f32, height as f32))
                    })
                });
                self.job = Some((tab.id, job));
                tab.stage = Stage::Decoding { info };
            }
            Err(problem) => tab.stage = stage_for(problem),
        }
    }

    /// The tool row and the image of the tab `id`, in what is left of the pane. Gives the
    /// artifact when its "Open in default app" was pressed.
    pub(super) fn draw(
        &mut self,
        ui: &mut Ui,
        id: PreviewId,
        requests: &mut Vec<UiRequest>,
    ) -> Option<OpenArtifact> {
        let tab = self.tabs.iter_mut().find(|tab| tab.id == id)?;
        let mut default_app = false;
        let warn = palette().WARNING_FG;
        let estimate = estimated_area(ui);
        let mut step = None;
        let mut fit_pressed = false;
        ui.horizontal_wrapped(|ui| match &tab.stage {
            Stage::Waiting => {
                ui.label(muted("Waiting to read the image…"));
            }
            Stage::Receiving { .. } => {
                ui.label(muted("Reading the image…"));
            }
            Stage::Decoding { .. } => {
                ui.label(muted("Decoding the image…"));
            }
            Stage::Lost(why) => {
                reason_label(ui, warn, why);
                if ui.add(ghost("Open again")).clicked() {
                    requests.push(UiRequest::Reopen(id));
                }
            }
            Stage::Failed(why) => {
                reason_label(ui, warn, why);
            }
            Stage::Shown { original, info, .. } => {
                ui.label(muted(info));
                let name = format!("Open {} in default app", tab.open.title);
                let button = ui.add(ghost(icons::with_icon(
                    icons::ARROW_SQUARE_OUT,
                    DEFAULT_APP_LABEL,
                )));
                default_app = labeled(button, &name).clicked();
                let now = tab.zoom.unwrap_or_else(|| fit_for(*original, estimate));
                if icon_button(ui, icons::MAGNIFYING_GLASS_MINUS, "Zoom out").clicked() {
                    step = Some(1.0 / ZOOM_STEP);
                }
                if icon_button(ui, icons::MAGNIFYING_GLASS_PLUS, "Zoom in").clicked() {
                    step = Some(ZOOM_STEP);
                }
                ui.label(format!("{}%", (now * 100.0).round() as u32));
                let fit = ui.add_enabled(tab.zoom.is_some(), ghost("Fit"));
                accessible(&fit, "Fit to pane");
                fit_pressed = fit.clicked();
            }
        });
        let Stage::Shown {
            texture, original, ..
        } = &tab.stage
        else {
            return None;
        };
        let original = *original;
        let area = ui.available_size().floor().max(Vec2::splat(IMAGE_MIN_SIDE));
        let fit = fit_for(original, area);
        let corner = ui.cursor().min;
        let mut now = tab.zoom.unwrap_or(fit);
        let mut scroll_to = None;
        // The scale asked for, and the point of the area that keeps its place: the middle for
        // a button, the pointer for Ctrl+wheel and pinch.
        let mut asked = None;
        if fit_pressed {
            tab.zoom = None;
            tab.offset = Vec2::ZERO;
            scroll_to = Some(Vec2::ZERO);
            now = fit;
        } else if let Some(step) = step {
            asked = Some((now * step, area / 2.0));
        } else {
            let (zoom, pointer) = ui.input(|input| (input.zoom_delta(), input.pointer.hover_pos()));
            if zoom != 1.0
                && let Some(pointer) = pointer
                && Rect::from_min_size(corner, area).contains(pointer)
            {
                asked = Some((now * zoom, pointer - corner));
            }
        }
        if let Some((wanted, anchor)) = asked {
            let to = wanted.clamp(MIN_ZOOM.min(fit), MAX_ZOOM);
            if (to - now).abs() > f32::EPSILON {
                let offset = anchored_offset(original, area, tab.offset, now, to, anchor);
                tab.zoom = Some(to);
                tab.offset = offset;
                scroll_to = Some(offset);
                now = to;
                ui.ctx().request_repaint();
            }
        }
        let shown = original * now;
        let content = shown.max(area);
        if scroll_to.is_some() {
            // The area that is left is not drawn again: its saved state is dropped, so a long
            // session of zooming does not keep one per step.
            let left = ui.make_persistent_id(("view-image", id, tab.scrolled));
            ui.data_mut(|data| data.remove::<egui::scroll_area::State>(left));
            tab.scrolled = tab.scrolled.wrapping_add(1);
        }
        let mut scroll = egui::ScrollArea::both()
            .id_salt(("view-image", id, tab.scrolled))
            .max_width(area.x)
            .max_height(area.y)
            .min_scrolled_width(IMAGE_MIN_SIDE)
            .min_scrolled_height(IMAGE_MIN_SIDE)
            .auto_shrink([false, false]);
        if let Some(offset) = scroll_to {
            scroll = scroll.scroll_offset(offset);
        }
        let output = scroll.show(ui, |ui| {
            let (whole, _) = ui.allocate_exact_size(content, Sense::hover());
            let at = Rect::from_center_size(whole.center(), shown);
            ui.put(
                at,
                egui::Image::new(SizedTexture::new(texture.id(), shown))
                    .fit_to_exact_size(shown)
                    .alt_text(tab.open.title.as_str()),
            );
        });
        tab.offset = output.state.clamped_offset();
        default_app.then(|| tab.open.clone())
    }
}

/// The bytes of an image that arrived for `open`: they must be a blob of that artifact (digest,
/// size) of the type the card declared, or nothing is decoded or handed to the system.
pub(super) fn verified_image(
    payload: DataPayload,
    open: &OpenArtifact,
) -> Result<(Vec<u8>, MediaType), Problem> {
    match accept_blob(payload, &open.reference, None) {
        Ok((bytes, media)) if media.mime() == open.media_type => Ok((bytes, media)),
        Ok(_) => Err(Problem::DigestMismatch),
        Err(problem) => Err(problem),
    }
}

/// The scale at which the image fits `area` without being enlarged.
fn fit_for(original: Vec2, area: Vec2) -> f32 {
    (area.x / original.x).min(area.y / original.y).min(1.0)
}

/// What is left of the pane for the image, as far as it is known before the tool row is
/// drawn (the row is one line of buttons).
fn estimated_area(ui: &Ui) -> Vec2 {
    let left = ui.available_size();
    let row = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
    vec2(left.x, left.y - row)
        .floor()
        .max(Vec2::splat(IMAGE_MIN_SIDE))
}

/// Where the area is scrolled to after the scale changed from `from` to `to`, so that the
/// point of the image under `anchor` (measured from the area's corner) stays under it. Each
/// axis on its own: the image is centered while it is smaller than the area, which is a
/// margin `pad` that scrolling does not have.
fn anchored_offset(
    original: Vec2,
    area: Vec2,
    offset: Vec2,
    from: f32,
    to: f32,
    anchor: Vec2,
) -> Vec2 {
    let axis = |o: f32, a: f32, offset: f32, v: f32| {
        let pad = |scale: f32| (a - o * scale).max(0.0) / 2.0;
        let under = ((offset + v - pad(from)) / from).clamp(0.0, o);
        (under * to + pad(to) - v).clamp(0.0, (o * to - a).max(0.0))
    };
    vec2(
        axis(original.x, area.x, offset.x, anchor.x),
        axis(original.y, area.y, offset.y, anchor.y),
    )
}

#[cfg(test)]
impl Images {
    /// Holds the next decode back until the returned sender is used or dropped (a test's
    /// signal, not a clock).
    pub(super) fn hold_next_decode(&mut self) -> std::sync::mpsc::Sender<()> {
        let (release, gate) = std::sync::mpsc::channel();
        self.gate = Some(gate);
        release
    }

    pub(super) fn decode_is_held(&self) -> bool {
        self.gate.is_some()
    }

    pub(super) fn texture_count(&self) -> usize {
        self.tabs
            .iter()
            .filter(|tab| matches!(tab.stage, Stage::Shown { .. }))
            .count()
    }

    /// Waits for the decode in work (on the thread itself, never on a clock) and hands its
    /// result to the tab, as the pass that polls it would.
    pub(super) fn finish_decode(&mut self, egui_ctx: &Context) {
        let (id, job) = self.job.take().expect("a decode is running");
        let result = job.wait();
        self.decoded(egui_ctx, id, result);
    }

    /// Waits for the thread of the decode in work to end, whether or not anyone waits for it.
    pub(super) fn join_decode(&mut self) {
        if let Some((_, job)) = self.job.as_mut() {
            job.join();
        }
    }

    pub(super) fn decoding(&self) -> bool {
        self.job.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zooming_about_the_middle_keeps_the_middle_where_it_was() {
        // The example of the design: a 400-wide image in a 500-wide area, 100% to 200%.
        let at = anchored_offset(
            vec2(400.0, 200.0),
            vec2(500.0, 500.0),
            Vec2::ZERO,
            1.0,
            2.0,
            vec2(250.0, 250.0),
        );
        assert!((at.x - 150.0).abs() < 0.01, "{at:?}");
        let back = anchored_offset(
            vec2(400.0, 200.0),
            vec2(500.0, 500.0),
            at,
            2.0,
            1.0,
            vec2(250.0, 250.0),
        );
        assert!(back.x.abs() < 0.01, "{back:?}");
    }

    #[test]
    fn the_fit_never_enlarges_and_keeps_the_proportions() {
        assert_eq!(fit_for(vec2(100.0, 50.0), vec2(500.0, 500.0)), 1.0);
        assert_eq!(fit_for(vec2(1000.0, 500.0), vec2(500.0, 500.0)), 0.5);
        assert_eq!(fit_for(vec2(100.0, 400.0), vec2(500.0, 200.0)), 0.5);
    }
}
