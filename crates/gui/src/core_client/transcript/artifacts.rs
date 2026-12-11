//! The card a conversation shows where its owner presented artifacts: the presentation's
//! title and caption, and for each artifact its title, caption, type and an Open button.
//! Nothing is read to draw it, and nothing but a reference leaves it: Open asks the shell,
//! which hands an image to the artifacts feature and a page to the browser preview.
use std::hash::{Hash, Hasher};

use egui::{Align2, Color32, FontId, Label, Rect, RichText, Sense, Ui, pos2, vec2};
use workbench_protocol::{
    ids::ThreadId,
    namespaces::artifacts::{ArtifactPresentationView, ArtifactRef, PresentedArtifactView},
    views::CommittedMessage,
};

use super::Effect;
use super::cards::Env;
use crate::core_client::card_snapshots::CardView;
use crate::theme::icons;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{accessible, ghost, soft_frame};

const HTML: &str = "text/html";

/// The least height of a page card's picture frame.
const MIN_PREVIEW_HEIGHT: f32 = 120.0;
/// The most of the conversation's view a picture frame takes.
const MAX_VIEW_SHARE: f32 = 0.7;

/// The height of a page card's picture frame for a card `width` wide in a conversation whose
/// view is `viewport` high: 16:9 of the width, at most 0.7 of the view, and at least 120. Where
/// the view is so low that the two limits meet, the least wins. It does not depend on what the
/// frame shows, so the rows below it, and the scroll position, stay where they are when a
/// picture arrives.
pub(super) fn frame_height(width: f32, viewport: f32) -> f32 {
    (width * 9.0 / 16.0)
        .min(viewport * MAX_VIEW_SHARE)
        .max(MIN_PREVIEW_HEIGHT)
}

/// What Open on a card asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenArtifact {
    pub reference: ArtifactRef,
    pub title: String,
    pub media_type: String,
}

impl OpenArtifact {
    /// A page goes to the browser preview; every other artifact to the artifacts feature.
    pub fn is_page(&self) -> bool {
        self.media_type == HTML
    }
}

/// The reference Open sends: the artifact of the card, in the conversation the card was
/// committed to and the project that conversation belongs to. `None` when the conversation's
/// project is not known, which leaves Open off.
fn open_request(
    project: Option<&workbench_protocol::ids::ProjectId>,
    thread: &ThreadId,
    item: &PresentedArtifactView,
) -> Option<OpenArtifact> {
    let reference = ArtifactRef {
        project: project?.clone(),
        thread: thread.clone(),
        artifact_id: item.artifact_id.clone(),
        digest: item.digest.clone(),
    };
    reference.validate().ok()?;
    Some(OpenArtifact {
        reference,
        title: item.title.clone(),
        media_type: item.media_type.clone(),
    })
}

fn media_icon(media_type: &str) -> &'static str {
    if media_type == HTML {
        icons::FILE_HTML
    } else {
        icons::IMAGE
    }
}

/// What changes the look of a card, for the view that keeps the messages in place. The shown
/// text itself is hashed: the same length with a line break elsewhere changes a card's height.
pub(super) fn fingerprint(presentation: &ArtifactPresentationView, hasher: &mut impl Hasher) {
    presentation.title.hash(hasher);
    presentation.caption.hash(hasher);
    presentation.artifacts.len().hash(hasher);
    for item in &presentation.artifacts {
        item.title.hash(hasher);
        item.caption.hash(hasher);
        item.media_type.hash(hasher);
    }
}

pub(super) fn card(
    ui: &mut Ui,
    env: &mut Env<'_, '_>,
    message: &CommittedMessage,
    shown_in: &ThreadId,
    viewport: f32,
) {
    let Some(presentation) = &message.presentation else {
        return;
    };
    let project = env
        .cache
        .threads
        .get(message.thread.as_str())
        .map(|thread| &thread.project);
    ui.push_id(
        ("artifacts", message.run.as_str(), message.index.get()),
        |ui| {
            soft_frame(palette().SURFACE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let heading = presentation.title.as_deref().unwrap_or("Artifacts");
                ui.label(medium(icons::with_icon(icons::IMAGES, heading)));
                if let Some(caption) = presentation.caption.as_deref().filter(|c| !c.is_empty()) {
                    ui.add(Label::new(muted(caption)).wrap());
                }
                if presentation.artifacts.is_empty() {
                    ui.label(muted("No artifacts were presented."));
                }
                for (at, item) in presentation.artifacts.iter().enumerate() {
                    ui.push_id(at, |ui| {
                        let request = open_request(project, &message.thread, item);
                        if row(ui, item, project.is_some()) {
                            match request.clone() {
                                Some(request) => env.effects.push(Effect::OpenArtifact(request)),
                                None => env.effects.push(Effect::Status(
                                    "This artifact cannot be opened.".to_owned(),
                                )),
                            }
                        }
                        if item.media_type == HTML {
                            // A page opens only from the conversation it was committed to: a
                            // card a branch inherits is shown, but not pressable.
                            let pressable = message.thread == *shown_in;
                            picture(ui, env, request.as_ref(), pressable, &item.title, viewport);
                        }
                    });
                }
            });
        },
    );
}

/// The still picture of a page, in a frame of one height for every state ([`frame_height`]). A
/// frame in view asks for its picture; pressing it opens the artifact as Open does (it takes
/// no press where Open is off or the card is another conversation's, which the shell would drop),
/// and the wheel over it is left to the conversation.
fn picture(
    ui: &mut Ui,
    env: &mut Env<'_, '_>,
    request: Option<&OpenArtifact>,
    pressable: bool,
    title: &str,
    viewport: f32,
) {
    let height = frame_height(ui.available_width(), viewport);
    let pressable = pressable && request.is_some();
    let sense = if pressable {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (frame, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), sense);
    ui.painter()
        .rect_filled(frame, R_SM, palette().SURFACE_RAISED);
    let mut hovered = false;
    if let Some(request) = request.filter(|_| pressable) {
        accessible(&response, &format!("Preview of {title}"));
        hovered = response.hovered();
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if response.clicked() {
            env.effects.push(Effect::OpenArtifact(request.clone()));
        }
    }
    let view = match request {
        Some(request) => {
            if ui.is_rect_visible(frame) {
                env.effects
                    .push(Effect::SnapshotCandidate(request.reference.clone()));
            }
            env.cache.card_snapshots.view(ui.ctx(), &request.reference)
        }
        None => CardView::Unavailable,
    };
    let words = match view {
        CardView::Picture(texture) => {
            let size = texture.resolution_vec2();
            let scale = (frame.width() / size.x).min(frame.height() / size.y);
            let shown = Rect::from_center_size(frame.center(), size * scale);
            let tint = if hovered {
                Color32::from_gray(209)
            } else {
                Color32::WHITE
            };
            ui.painter().image(
                texture.id(),
                shown,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                tint,
            );
            None
        }
        CardView::NotTaken => Some("Preview not loaded"),
        CardView::Making => Some("Preparing preview…"),
        CardView::Failed => Some("Preview could not be shown"),
        CardView::Unavailable => Some("Preview not available"),
    };
    if let Some(words) = words {
        ui.painter().text(
            frame.center(),
            Align2::CENTER_CENTER,
            words,
            FontId::proportional(FONT_SMALL),
            palette().TEXT_MUTED,
        );
    }
    let edge = if response.has_focus() {
        Some(palette().ACCENT)
    } else {
        hovered.then(|| palette().BORDER)
    };
    if let Some(edge) = edge {
        ui.painter().rect_stroke(
            frame,
            R_SM,
            egui::Stroke::new(1.0, edge),
            egui::StrokeKind::Inside,
        );
    }
}

/// One artifact; true when its Open was pressed.
fn row(ui: &mut Ui, item: &PresentedArtifactView, can_open: bool) -> bool {
    let mut pressed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(media_icon(&item.media_type)).color(palette().TEXT_MUTED));
        ui.label(medium(item.title.as_str()).color(palette().TEXT));
        ui.label(muted(item.media_type.as_str()).size(FONT_SMALL));
        let button = ui.add_enabled(
            can_open,
            ghost(RichText::new(icons::with_icon(
                icons::ARROW_SQUARE_OUT,
                "Open",
            ))),
        );
        accessible(&button, &format!("Open {}", item.title));
        let button = if can_open {
            button
        } else {
            button.on_disabled_hover_text("The conversation's project is not available.")
        };
        pressed = button.clicked();
    });
    if let Some(caption) = item.caption.as_deref().filter(|c| !c.is_empty()) {
        ui.add(Label::new(muted(caption).size(FONT_SMALL)).wrap());
    }
    pressed
}

#[cfg(test)]
mod tests;
