//! The pictures image cards of a conversation show: one reduced copy of each image artifact in
//! view, put on the projection's [`CardBoard`] (the board the page cards use; an image and a page
//! are never the same artifact).
//!
//! The conversation says which cards are in view ([`ArtifactsFeature::want_previews`]); the
//! feature takes them one at a time, whether or not its panel is drawn: the bytes come through
//! the data plane by reference and are checked against the reference's digest exactly as the
//! pane's image is ([`accept_blob`]), decoded under the same limits on a thread of its own, and
//! reduced there to at most [`MAX_WIDTH`]×[`MAX_HEIGHT`], so a card never keeps more than a
//! reduced picture. The slot is released as soon as the bytes are taken. Nothing is retried: an
//! image that failed stays failed (the card offers Open only) until the projection changes.
use egui::ColorImage;
use workbench_protocol::namespaces::artifacts::ArtifactRef;

use super::{ArtifactsFeature, DataNotice, DataSource, FeatureContext, accept_blob, image};
use crate::core_client::card_snapshots::CardBoard;

/// The largest picture kept for a card (twice what a card shows, for a sharp one on a dense
/// screen).
pub(super) const MAX_WIDTH: usize = 1280;
pub(super) const MAX_HEIGHT: usize = 960;

#[derive(Default)]
enum Stage {
    #[default]
    Idle,
    /// The bytes of `artifact` are on their way as data request `tag`.
    Receiving { artifact: ArtifactRef, tag: u64 },
    /// The picture of `artifact` is being decoded.
    Decoding {
        artifact: ArtifactRef,
        job: image::Job,
    },
    /// A decode nobody waits for any more: no new one starts before its thread has ended.
    Draining(image::Job),
}

#[derive(Default)]
pub(super) struct Previews {
    /// The image cards in view when the conversation was last drawn, in the order drawn.
    wanted: Vec<ArtifactRef>,
    /// The page cards in view then: their pictures are not pushed out to make room for ours.
    pages: Vec<ArtifactRef>,
    /// Used to wake the thread that draws when a decode ends.
    egui: Option<egui::Context>,
    /// The board the picture in work is for.
    board: Option<CardBoard>,
    stage: Stage,
}

impl Previews {
    /// Everything in work is void (the connection or the projection it was for is gone).
    pub(super) fn reset(&mut self) {
        self.wanted.clear();
        self.pages.clear();
        let board = self.board.take();
        self.stage = match std::mem::take(&mut self.stage) {
            Stage::Receiving { artifact, .. } => {
                if let Some(board) = &board {
                    board.forget(&artifact);
                }
                Stage::Idle
            }
            Stage::Decoding { artifact, mut job } => {
                if let Some(board) = &board {
                    board.forget(&artifact);
                }
                job.abandon();
                Stage::Draining(job)
            }
            other => other,
        };
    }

    #[cfg(test)]
    pub(super) fn idle(&self) -> bool {
        matches!(self.stage, Stage::Idle)
    }

    #[cfg(test)]
    pub(super) fn decoding(&mut self) -> Option<&mut image::Job> {
        match &mut self.stage {
            Stage::Decoding { job, .. } => Some(job),
            _ => None,
        }
    }
}

impl ArtifactsFeature {
    /// The image cards in view now, and the page cards in view now (whose pictures share the
    /// board). True when the image cards changed what is asked for.
    pub fn want_previews(
        &mut self,
        egui_ctx: &egui::Context,
        images: Vec<ArtifactRef>,
        pages: Vec<ArtifactRef>,
    ) -> bool {
        self.previews.egui = Some(egui_ctx.clone());
        self.previews.pages = pages;
        let changed = self.previews.wanted != images;
        self.previews.wanted = images;
        changed
    }

    /// The image cards in view as the last [`Self::want_previews`] told it.
    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::core_client::features) fn wanted_previews(&self) -> &[ArtifactRef] {
        &self.previews.wanted
    }

    /// A data notice for the picture in work, if it is that request's. True when it was.
    pub(super) fn preview_notice(&mut self, tag: u64, notice: &DataNotice) -> bool {
        let Stage::Receiving {
            artifact,
            tag: waited,
        } = &self.previews.stage
        else {
            return false;
        };
        if *waited != tag {
            return false;
        }
        match notice {
            // Taken at the next pass.
            DataNotice::Started | DataNotice::Ready | DataNotice::Completed => {
                if let Some(egui) = &self.previews.egui {
                    egui.request_repaint();
                }
            }
            DataNotice::Cancelled | DataNotice::Failed(_) => {
                // The slot is gone with it.
                if let Some(board) = &self.previews.board {
                    board.failed(artifact);
                }
                self.previews.stage = Stage::Idle;
            }
        }
        true
    }

    /// The work a pass owes the pictures: the decode that finished, the bytes that arrived, the
    /// next card in view to ask for.
    pub(super) fn pump_previews(&mut self, ctx: &mut FeatureContext<'_>, available: bool) {
        let board = ctx.cache().card_snapshots.handle();
        if let Stage::Draining(job) = &self.previews.stage
            && job.finished()
        {
            self.previews.stage = Stage::Idle;
        }
        if let Stage::Decoding { artifact, job } = &self.previews.stage
            && let Some(result) = job.poll()
        {
            let artifact = artifact.clone();
            match result {
                Ok(picture) => {
                    // Not kept when every place is held by a card in view (of an image or a
                    // page): that card then offers Open only, like one that failed.
                    let shown: Vec<ArtifactRef> = self
                        .previews
                        .wanted
                        .iter()
                        .chain(&self.previews.pages)
                        .cloned()
                        .collect();
                    if !board.ready(&artifact, picture, &shown) {
                        board.failed(&artifact);
                    }
                }
                Err(_) => board.failed(&artifact),
            }
            self.previews.stage = Stage::Idle;
            if let Some(egui) = &self.previews.egui {
                egui.request_repaint();
            }
        }
        if let Stage::Receiving { artifact, tag } = &self.previews.stage
            && let Some(payload) = ctx.take_data(*tag)
        {
            let (artifact, tag) = (artifact.clone(), *tag);
            // The bytes are here: the slot is not needed for the decode.
            self.to_cancel.push(tag);
            let accepted = accept_blob(payload, &artifact, None);
            self.previews.stage = match (accepted, self.previews.egui.clone()) {
                (Ok((bytes, media)), Some(egui)) => Stage::Decoding {
                    artifact,
                    job: image::Job::spawn_with(0, egui, move || {
                        image::decode(&bytes, media).map(reduce)
                    }),
                },
                _ => {
                    board.failed(&artifact);
                    Stage::Idle
                }
            };
        }
        if matches!(self.previews.stage, Stage::Idle) && !ctx.reads_held() {
            let next = self
                .previews
                .wanted
                .iter()
                .find(|artifact| !board.known(artifact))
                .cloned();
            if let Some(artifact) = next {
                if !available || artifact.validate().is_err() {
                    board.failed(&artifact);
                } else {
                    board.making(&artifact);
                    let tag = self.next_tag();
                    ctx.start_data(tag, DataSource::Artifact(artifact.clone()));
                    self.previews.board = Some(board);
                    self.previews.stage = Stage::Receiving { artifact, tag };
                }
            }
        }
    }
}

/// `picture` as it is, or reduced to fit [`MAX_WIDTH`]×[`MAX_HEIGHT`] with its proportions kept.
pub(super) fn reduce(picture: ColorImage) -> ColorImage {
    reduce_within(picture, MAX_WIDTH, MAX_HEIGHT)
}

/// `picture` as it is, or reduced to fit `max_width`×`max_height`, proportions kept.
pub(in crate::core_client::features) fn reduce_within(
    picture: ColorImage,
    max_width: usize,
    max_height: usize,
) -> ColorImage {
    let [width, height] = picture.resolution();
    if width <= max_width && height <= max_height {
        return picture;
    }
    let scale = (max_width as f64 / width as f64).min(max_height as f64 / height as f64);
    let to_width = ((width as f64 * scale).round() as u32).max(1);
    let to_height = ((height as f64 * scale).round() as u32).max(1);
    // The pixels are premultiplied, and so is what is averaged here: reducing them as straight
    // colours would darken what is translucent.
    let bytes: Vec<u8> = picture
        .pixels()
        .iter()
        .flat_map(|pixel| pixel.to_array())
        .collect();
    let Some(source) = ::image::RgbaImage::from_raw(width as u32, height as u32, bytes) else {
        return picture;
    };
    let reduced = ::image::imageops::thumbnail(&source, to_width, to_height);
    ColorImage::new(
        [to_width as usize, to_height as usize],
        reduced
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| egui::Color32::from_rgba_premultiplied(p[0], p[1], p[2], p[3]))
            .collect(),
    )
}
