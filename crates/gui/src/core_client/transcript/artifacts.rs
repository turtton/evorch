//! The card a conversation shows where its owner presented artifacts: the presentation's
//! title and caption, and for each artifact its title, caption and type. A page or an image of
//! the conversation shown in the window has a split button: "Open in View", and a ▾ with the
//! other ways (the system's default app for a page; the Artifacts pane and the system's default
//! app for an image); an image has a preview of itself too (pressing it opens it in View). Where
//! there is no View (another conversation's card, the browser build) an image keeps its Open
//! button and a page has none: it is opened from the menu of its row (right click) and from its
//! enlarged view, in the system's default app. An image has no default app there.
//! Nothing is read to draw it, and nothing but a reference leaves it: a card in view only says
//! that its image is wanted (the artifacts feature reads and verifies it), Open in View and Open
//! ask the shell, which hands the artifact to the View pane or to the artifacts feature, and
//! "Open in default app" asks the shell to hand the verified page or image to the system (the
//! browser feature reads and verifies it).
use std::hash::{Hash, Hasher};

use egui::{
    Align, Align2, Color32, FontId, Label, Layout, Rect, RichText, Sense, Ui, UiBuilder, Vec2,
    pos2, vec2,
};
use workbench_protocol::{
    ids::ThreadId,
    namespaces::{
        artifacts::{ArtifactPresentationView, ArtifactRef, PresentedArtifactView},
        browser::data::MediaType,
    },
    views::CommittedMessage,
};

use super::Effect;
use super::cards::Env;
use crate::core_client::cache::Cache;
use crate::core_client::card_snapshots::CardView;
use crate::core_client::features::{FeatureId, browser::page_size_for};
use crate::core_client::inline_live::{
    CardKey, Declared, InlineHost, InlineSignal, InlineView, PageSurface, Stage, focus_page,
};
use crate::core_client::shell::feature_icon;
use crate::theme::icons;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{accessible, block_frame, compact_controls, ghost, labeled};

mod enlarged;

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
    /// Whether this is a page (read by the page reader). Every other artifact that reaches the
    /// default app is an image, read by reference through the data plane.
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

/// What changes the height of the image cards of `message` without the message changing: the
/// state of their pictures (a place, nothing, or the picture at its size). It is read from the
/// board, so it follows a picture that arrives and one that is pushed out, for the view that keeps
/// the messages in place.
pub(super) fn image_layout(cache: &Cache, message: &CommittedMessage, hasher: &mut impl Hasher) {
    let Some(presentation) = &message.presentation else {
        return;
    };
    let project = cache
        .threads
        .get(message.thread.as_str())
        .map(|thread| &thread.project);
    for item in &presentation.artifacts {
        if MediaType::from_mime(&item.media_type).is_none() {
            continue;
        }
        if let Some(request) = open_request(project, &message.thread, item) {
            cache.card_snapshots.shape(&request.reference).hash(hasher);
        }
    }
}

pub(super) fn card(
    ui: &mut Ui,
    env: &mut Env<'_, '_>,
    message: &CommittedMessage,
    shown_in: &ThreadId,
    viewport: f32,
    inline: Option<InlineHost<'_>>,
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
            block_frame(SP_2 as i8).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let heading = presentation.title.as_deref().unwrap_or("Artifacts");
                let gap = std::mem::replace(&mut ui.spacing_mut().item_spacing.y, HEADING_GAP);
                ui.label(medium(icons::with_icon(icons::IMAGES, heading)));
                ui.spacing_mut().item_spacing.y = gap;
                if let Some(caption) = presentation.caption.as_deref().filter(|c| !c.is_empty()) {
                    ui.add(Label::new(muted(caption)).wrap());
                }
                if presentation.artifacts.is_empty() {
                    ui.label(muted("No artifacts were presented."));
                }
                for (at, item) in presentation.artifacts.iter().enumerate() {
                    ui.push_id(at, |ui| {
                        let request = open_request(project, &message.thread, item);
                        let card = CardKey {
                            run: message.run.as_str().to_owned(),
                            index: message.index.get(),
                            item: at,
                        };
                        let is_live = item.media_type == HTML
                            && request.is_some()
                            && inline.as_ref().is_some_and(|host| {
                                host.live.is_some_and(|live| live.card == &card)
                            });
                        // Only a card of this conversation that a renderer can run, and whose
                        // still picture is not already known to be unavailable, can be enlarged.
                        let expand = request.as_ref().filter(|request| {
                            item.media_type == HTML
                                && message.thread == *shown_in
                                && inline.as_ref().is_some_and(|host| host.can_run)
                                && (is_live
                                    || !env.cache.card_snapshots.is_unavailable(&request.reference))
                        });
                        let is_html = item.media_type == HTML;
                        let is_image = MediaType::from_mime(&item.media_type).is_some();
                        // A page or an image of this conversation opens in the View pane,
                        // which only the conversation shown in the pane's window has: no
                        // other card, no browser tab.
                        let view = request.as_ref().filter(|_| {
                            cfg!(not(target_arch = "wasm32"))
                                && (is_html || is_image)
                                && message.thread == *shown_in
                                && inline.is_some()
                                && !crate::core_client::web_shell::is_web(ui.ctx())
                        });
                        // A page or an image goes to the default app only from the conversation
                        // it was committed to, in the project that conversation belongs to; an
                        // image only where it can also be opened in View (the desktop window of
                        // that conversation).
                        let default_app = request.as_ref().filter(|_| {
                            cfg!(not(target_arch = "wasm32"))
                                && message.thread == *shown_in
                                && (is_html || (is_image && view.is_some()))
                        });
                        let alternate = view.map(|_| {
                            if is_html {
                                Alternate::DefaultApp
                            } else {
                                Alternate::Artifacts
                            }
                        });
                        let entry =
                            ui.scope_builder(egui::UiBuilder::new().sense(Sense::click()), |ui| {
                                row(
                                    ui,
                                    item,
                                    project.is_some(),
                                    is_live,
                                    expand.is_some(),
                                    alternate,
                                )
                            });
                        let pressed = entry.inner;
                        if expand.is_some() || default_app.is_some() || view.is_some() {
                            entry.response.context_menu(|ui| {
                                if let Some(request) = view {
                                    let button = ui.button(icons::with_icon(
                                        feature_icon(FeatureId::Browser),
                                        VIEW_LABEL,
                                    ));
                                    accessible(&button, VIEW_LABEL);
                                    if button.clicked() {
                                        env.effects.push(Effect::OpenInView(request.clone()));
                                        ui.close();
                                    }
                                    if alternate == Some(Alternate::Artifacts) {
                                        let button = ui.button(icons::with_icon(
                                            icons::PACKAGE,
                                            ARTIFACTS_LABEL,
                                        ));
                                        accessible(&button, ARTIFACTS_LABEL);
                                        if button.clicked() {
                                            env.effects.push(Effect::OpenArtifact(request.clone()));
                                            ui.close();
                                        }
                                    }
                                }
                                if let Some(request) = expand {
                                    let button =
                                        ui.button(icons::with_icon(icons::CORNERS_OUT, "Expand"));
                                    if button.clicked() {
                                        env.effects.push(Effect::Inline(InlineSignal::Enlarge {
                                            card: card.clone(),
                                            artifact: request.reference.clone(),
                                            viewport: enlarged::page_size(ui.ctx()),
                                        }));
                                        ui.close();
                                    }
                                }
                                if let Some(request) = default_app {
                                    let button = ui.button(icons::with_icon(
                                        icons::ARROW_SQUARE_OUT,
                                        enlarged::OPEN_LABEL,
                                    ));
                                    accessible(
                                        &button,
                                        &format!("Open {} in default app", item.title),
                                    );
                                    if button.clicked() {
                                        env.effects.push(Effect::OpenInDefaultApp(request.clone()));
                                        ui.close();
                                    }
                                }
                            });
                        }
                        if pressed.stop {
                            env.effects.push(Effect::Inline(InlineSignal::Stop));
                        }
                        if let Some(request) = expand.filter(|_| pressed.expand) {
                            env.effects.push(Effect::Inline(InlineSignal::Enlarge {
                                card: card.clone(),
                                artifact: request.reference.clone(),
                                viewport: enlarged::page_size(ui.ctx()),
                            }));
                        }
                        if let Some(request) = view {
                            if pressed.view {
                                env.effects.push(Effect::OpenInView(request.clone()));
                            }
                            if pressed.alternate {
                                env.effects.push(match alternate {
                                    Some(Alternate::DefaultApp) => {
                                        Effect::OpenInDefaultApp(request.clone())
                                    }
                                    _ => Effect::OpenArtifact(request.clone()),
                                });
                            }
                            if pressed.default_app {
                                env.effects.push(Effect::OpenInDefaultApp(request.clone()));
                            }
                        }
                        if pressed.open {
                            match request.clone() {
                                Some(request) => env.effects.push(Effect::OpenArtifact(request)),
                                None => env.effects.push(Effect::Status(
                                    "This artifact cannot be opened.".to_owned(),
                                )),
                            }
                        }
                        if is_html {
                            // A page opens only from the conversation it was committed to: a
                            // card a branch inherits is shown, but not pressable.
                            let pressable = message.thread == *shown_in;
                            let page = Page {
                                request: request.as_ref(),
                                pressable,
                                title: &item.title,
                                viewport,
                                inline: inline.map(|host| (host, card)),
                            };
                            picture(ui, env, page);
                        } else if let Some(request) = request
                            .as_ref()
                            .filter(|_| MediaType::from_mime(&item.media_type).is_some())
                            && image_preview(ui, env, request, &item.title)
                        {
                            env.effects.push(if view.is_some() {
                                Effect::OpenInView(request.clone())
                            } else {
                                Effect::OpenArtifact(request.clone())
                            });
                        }
                    });
                }
            });
        },
    );
}

/// The gap between an artifacts card's heading and what follows it.
const HEADING_GAP: f32 = 2.0;

/// The padding at the sides of an artifact's row and of the buttons in it.
const ITEM_PADDING_X: f32 = 6.0;

/// The most of an image card's picture, and of the place held for it while it is read.
const PREVIEW_MAX_WIDTH: f32 = 640.0;
const PREVIEW_MAX_HEIGHT: f32 = 480.0;
const PREVIEW_PLACEHOLDER_HEIGHT: f32 = 96.0;

/// The picture of an image card, as large as fits [`PREVIEW_MAX_WIDTH`]×[`PREVIEW_MAX_HEIGHT`]
/// and the width of the conversation, never enlarged. A card in view asks for its picture; until
/// it is there a small place is held, and an image that could not be read leaves the row as it
/// is (its Open button). True when the picture was pressed.
fn image_preview(ui: &mut Ui, env: &mut Env<'_, '_>, request: &OpenArtifact, title: &str) -> bool {
    // The browser build has no way to read the picture (its connection carries no data), so the
    // card keeps its Open only: no candidate, no place held.
    if cfg!(target_arch = "wasm32") || crate::core_client::web_shell::is_web(ui.ctx()) {
        return false;
    }
    let view = env.cache.card_snapshots.view(ui.ctx(), &request.reference);
    let (rect, response) = match &view {
        CardView::Failed | CardView::Unavailable => return false,
        CardView::Picture(texture) => {
            let size = texture.resolution_vec2();
            let width = ui.available_width().min(PREVIEW_MAX_WIDTH);
            let scale = (width / size.x).min(PREVIEW_MAX_HEIGHT / size.y).min(1.0);
            ui.add_space(SP_1);
            let (rect, response) = ui.allocate_exact_size(size * scale, Sense::click());
            ui.painter().image(
                texture.id(),
                rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            (rect, response)
        }
        CardView::NotTaken | CardView::Making => {
            let (rect, response) = ui.allocate_exact_size(
                vec2(ui.available_width(), PREVIEW_PLACEHOLDER_HEIGHT),
                Sense::click(),
            );
            ui.painter()
                .rect_filled(rect, R_SM, palette().SURFACE_RAISED);
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Loading preview…",
                FontId::proportional(FONT_SMALL),
                palette().TEXT_MUTED,
            );
            (rect, response)
        }
    };
    if ui.is_rect_visible(rect) {
        env.effects
            .push(Effect::ImageCandidate(request.reference.clone()));
    }
    accessible(&response, &format!("Preview of {title}"));
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.clicked()
}

/// What a page card's picture frame is drawn with.
struct Page<'a> {
    request: Option<&'a OpenArtifact>,
    pressable: bool,
    title: &'a str,
    /// The height of the area the transcript is shown in.
    viewport: f32,
    /// The conversation's live page and where this card is, when this conversation may have one.
    inline: Option<(InlineHost<'a>, CardKey)>,
}

/// The picture of a page in a frame of one height for every state ([`frame_height`]). A frame in
/// view asks for its still picture. Pressing it makes the card the live page of the conversation
/// where the conversation has one and a renderer can run it; anywhere else (no live page offered, no
/// renderer, a card the conversation only inherits, no project) it takes no press. The wheel over a
/// still frame is left to the conversation.
fn picture(ui: &mut Ui, env: &mut Env<'_, '_>, page: Page<'_>) {
    let Page {
        request,
        pressable,
        title,
        viewport,
        inline,
    } = page;
    if let (Some((host, key)), Some(request)) = (&inline, request)
        && let Some(live) = host.live.filter(|live| live.card == key)
    {
        if live.enlarged {
            let height = frame_height(ui.available_width(), viewport);
            enlarged::show(ui, env, request, height, live);
        } else {
            live_picture(ui, env, request, title, viewport, live);
        }
        return;
    }
    let height = frame_height(ui.available_width(), viewport);
    // A press makes the card the live page where the conversation has one and a renderer can run
    // it; anywhere else the frame is a picture and takes none.
    let own_conversation = pressable;
    let activates = inline.as_ref().is_some_and(|(host, _)| host.can_run);
    let pressable = pressable && request.is_some() && activates;
    let sense = if pressable {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (frame, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), sense);
    ui.painter()
        .rect_filled(frame, R_SM, palette().SURFACE_RAISED);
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
    let mut hovered = false;
    if let Some(request) = request.filter(|_| pressable) {
        accessible(&response, &format!("Preview of {title}"));
        hovered = response.hovered();
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if response.clicked() {
            // A page the renderer cannot show has nothing to show in place.
            if let Some((_, key)) = &inline
                && !matches!(view, CardView::Unavailable)
            {
                env.effects.push(Effect::Inline(InlineSignal::Activate {
                    card: key.clone(),
                    artifact: request.reference.clone(),
                    viewport: page_size_for(ui.ctx(), frame.width(), frame.height()),
                }));
            }
        }
    }
    let words = match view {
        CardView::Picture(texture) => {
            let tint = if hovered {
                Color32::from_gray(209)
            } else {
                Color32::WHITE
            };
            paint_contained(ui, frame, &texture, tint);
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
        // Where no renderer can show the page, the frame says so from the first frame on, and
        // offers the one thing that can still be done with it.
        if cfg!(not(target_arch = "wasm32"))
            && own_conversation
            && inline.as_ref().is_some_and(|(host, _)| !host.can_run)
            && let Some(request) = request
        {
            let open = ui.place(
                place_below(frame, frame.center().y + FONT_SMALL),
                ghost(UNAVAILABLE_LABEL),
            );
            accessible(&open, &format!("Open {title} in default app"));
            if open.clicked() {
                env.effects.push(unavailable_action(request));
            }
        }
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

/// `texture` shown whole inside `frame`, as large as fits.
pub(in crate::core_client) fn paint_contained(
    ui: &Ui,
    frame: Rect,
    texture: &egui::TextureHandle,
    tint: Color32,
) {
    let size = texture.resolution_vec2();
    let scale = (frame.width() / size.x).min(frame.height() / size.y);
    let shown = Rect::from_center_size(frame.center(), size * scale);
    ui.painter().image(
        texture.id(),
        shown,
        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        tint,
    );
}

/// The least of the page that has to be in view for it to count as shown.
const MIN_VISIBLE_PX: f32 = 8.0;

/// What a live page's frame shows and says of itself, in the card and in the enlarged modal.
struct Face {
    /// The page is in view (a part of at least [`MIN_VISIBLE_PX`] each way).
    visible: bool,
    /// The page has the keyboard.
    focused: bool,
    /// Where the words in the frame end, for what is placed below them.
    label_bottom: f32,
}

/// The frame of the live page: the page takes the keyboard once it runs and is pressed, and the
/// wheel goes to it only while it has the keyboard and the pointer is over it. What it shows
/// follows the stage: the newest frame, or the picture the card had with the words that say why
/// there is none.
fn paint_face(
    ui: &mut Ui,
    title: &str,
    view: InlineView<'_>,
    frame: Rect,
    response: &egui::Response,
) -> Face {
    let live = view.stage == Stage::Live;
    let clipped = frame.intersect(ui.clip_rect());
    // A pass that egui is to throw away and draw again (something was measured anew, such as the
    // composer) is not a pass in which the page went out of view: it neither loses the keyboard
    // nor the input that only this first pass carries.
    let shown = ui.is_visible() || ui.ctx().will_discard();
    let visible = shown
        && clipped.is_positive()
        && clipped.width() >= MIN_VISIBLE_PX
        && clipped.height() >= MIN_VISIBLE_PX;
    let mut focused = false;
    if live {
        accessible(response, &format!("Live preview of {title}"));
        focused = focus_page(ui, response, frame, true);
        if focused && !visible {
            response.surrender_focus();
            focused = false;
        }
        if focused && response.hovered() {
            ui.input_mut(|input| input.smooth_scroll_delta = Vec2::ZERO);
        }
    } else if response.has_focus() {
        response.surrender_focus();
    }

    ui.painter()
        .rect_filled(frame, R_SM, palette().SURFACE_RAISED);
    let words = match (view.stage, view.frame) {
        (Stage::Live, Some(texture)) => {
            ui.painter().image(
                texture.id(),
                frame,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            None
        }
        (stage, _) => {
            if let Some(still) = view.still {
                paint_contained(ui, frame, still, Color32::from_gray(110));
            }
            match stage {
                Stage::Live => Some(("Waiting for the first frame…", palette().TEXT_MUTED)),
                Stage::Loading => Some(("Opening…", palette().TEXT_MUTED)),
                Stage::Lost(why) | Stage::Unavailable(why) => Some((why, palette().WARNING_FG)),
            }
        }
    };
    let mut label_bottom = frame.center().y;
    if let Some((words, color)) = words {
        let galley = ui.painter().layout(
            words.to_owned(),
            FontId::proportional(FONT_SMALL),
            color,
            frame.width() - 2.0 * SP_3,
        );
        let at = pos2(
            frame.center().x - galley.size().x / 2.0,
            frame.center().y - galley.size().y / 2.0,
        );
        label_bottom = at.y + galley.size().y;
        ui.painter().galley(at, galley, color);
    }
    let edge = if focused {
        Some(palette().ACCENT)
    } else if response.hovered() {
        Some(palette().BORDER)
    } else {
        None
    };
    if let Some(edge) = edge {
        ui.painter().rect_stroke(
            frame,
            R_SM,
            egui::Stroke::new(1.0, edge),
            egui::StrokeKind::Inside,
        );
    }
    Face {
        visible,
        focused,
        label_bottom,
    }
}

/// Where a button goes below the words of a frame.
fn place_below(frame: Rect, label_bottom: f32) -> Rect {
    Rect::from_center_size(
        pos2(frame.center().x, label_bottom + SP_3 + SP_2),
        vec2(frame.width() / 2.0, 24.0),
    )
}

/// The card that is the live page of the conversation, in the same frame the still picture had.
/// Every frame it says whether the page is in view, who has the keyboard and how large it is,
/// and what input there was ([`Declared`]); the page itself is the feature's.
fn live_picture(
    ui: &mut Ui,
    env: &mut Env<'_, '_>,
    request: &OpenArtifact,
    title: &str,
    viewport: f32,
    view: InlineView<'_>,
) {
    let live = view.stage == Stage::Live;
    let height = frame_height(ui.available_width(), viewport);
    let sense = if live {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let (frame, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), sense);
    let face = paint_face(ui, title, view, frame, &response);
    let (visible, focused) = (face.visible, face.focused);
    let below = place_below(frame, face.label_bottom);
    match view.stage {
        Stage::Lost(_) => {
            let again = ui.place(below, ghost("Open again"));
            if again.clicked() {
                env.effects.push(Effect::Inline(InlineSignal::Reopen));
            }
        }
        Stage::Unavailable(_) => {
            let open = ui.place(below, ghost(UNAVAILABLE_LABEL));
            if open.clicked() {
                env.effects.push(unavailable_action(request));
            }
        }
        Stage::Loading | Stage::Live => {}
    }

    let reading = live && visible;
    let surface = reading.then(|| {
        let (time, hover_pos) = ui.input(|input| (input.time, input.pointer.hover_pos()));
        PageSurface {
            rect: frame,
            hovered: response.hovered() && focused,
            time,
            hover_pos,
        }
    });
    let events = if reading {
        ui.input(|input| input.events.clone())
    } else {
        Vec::new()
    };
    env.effects
        .push(Effect::Inline(InlineSignal::Declared(Box::new(Declared {
            card: view.card.clone(),
            visible,
            focused: focused && visible,
            surface,
            events,
            viewport: page_size_for(ui.ctx(), frame.width(), frame.height()),
        }))));
}

/// What the card offers where no renderer can show its page. Both the word and what it does
/// are here, in one place.
const UNAVAILABLE_LABEL: &str = enlarged::OPEN_LABEL;

fn unavailable_action(request: &OpenArtifact) -> Effect {
    Effect::OpenInDefaultApp(request.clone())
}

const VIEW_LABEL: &str = "Open in View";
const ARTIFACTS_LABEL: &str = "Open in Artifacts";

/// What the menu of a row's split button offers besides View.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alternate {
    /// A page: the system's program for HTML.
    DefaultApp,
    /// An image: the Artifacts pane, and the system's program for it after that.
    Artifacts,
}

/// What was pressed in the row of one artifact.
#[derive(Default)]
struct RowPressed {
    open: bool,
    /// "Open in View", the split button's main part.
    view: bool,
    /// The other entry of the split button's menu.
    alternate: bool,
    /// An image's "Open in default app", the last entry of the split button's menu.
    default_app: bool,
    /// "Stop live page", on the card that is the live page.
    stop: bool,
    expand: bool,
}

/// One artifact's row: its Open in View with the menu beside it where the artifact can be
/// opened there, else (an image) its Open; its Expand where the card can be enlarged, and (on
/// the card that is the live page) its Stop. Stop and Expand are in the header, outside the
/// page's own input area, so pressing them never reaches the page.
fn row(
    ui: &mut Ui,
    item: &PresentedArtifactView,
    can_open: bool,
    live: bool,
    can_expand: bool,
    view: Option<Alternate>,
) -> RowPressed {
    let mut pressed = RowPressed::default();
    compact_controls(ui, (ITEM_PADDING_X, FONT_SMALL), |ui| {
        ui.horizontal_wrapped(|ui| {
            // These are not selectable text: a label that senses clicks would take the right click that
            // opens the row's menu.
            ui.add(
                Label::new(RichText::new(media_icon(&item.media_type)).color(palette().TEXT_MUTED))
                    .selectable(false),
            );
            ui.add(Label::new(medium(item.title.as_str()).color(palette().TEXT)).selectable(false));
            ui.add(Label::new(muted(item.media_type.as_str()).size(FONT_SMALL)).selectable(false));
            if live {
                let stop = labeled(
                    ui.add(ghost(RichText::new(icons::STOP_CIRCLE))),
                    "Stop live page",
                )
                .on_hover_text("Stop live page");
                pressed.stop = stop.clicked();
            }
            if can_expand {
                let name = format!("Expand {}", item.title);
                pressed.expand =
                    labeled(ui.add(ghost(RichText::new(icons::CORNERS_OUT))), &name).clicked();
            }
            // Where there is no View (another conversation's card, the browser build) a page
            // has no button here: it is opened from the menu of the row and from the enlarged
            // view, in the system's default app.
            if let Some(alternate) = view {
                let split = open_split(ui, &item.title, alternate);
                (pressed.view, pressed.alternate, pressed.default_app) =
                    (split.view, split.other, split.default_app);
            } else if item.media_type != HTML {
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
                pressed.open = button.clicked();
            }
        });
    });
    if let Some(caption) = item.caption.as_deref().filter(|c| !c.is_empty()) {
        ui.add(Label::new(muted(caption).size(FONT_SMALL)).wrap());
    }
    pressed
}

/// Room the split button's parts are measured in: more than any card is wide.
const SPLIT_MEASURE_WIDTH: f32 = 4096.0;

/// The two buttons of the split button and the thin line between them: the main part and the ▾.
fn split_parts(ui: &mut Ui) -> (egui::Response, egui::Response) {
    ui.spacing_mut().item_spacing.x = 0.0;
    let main = ui.add(ghost(RichText::new(icons::with_icon(
        feature_icon(FeatureId::Browser),
        VIEW_LABEL,
    ))));
    let (line, _) = ui.allocate_exact_size(
        vec2(1.0, ui.spacing().interact_size.y.min(CONTROL_COMPACT)),
        Sense::hover(),
    );
    ui.painter().rect_filled(line, 0.0, palette().BORDER);
    let caret = ui.add(ghost(RichText::new(icons::CARET_DOWN)));
    (main, caret)
}

/// What was pressed in a split button.
#[derive(Default)]
struct SplitPressed {
    view: bool,
    /// The other entry of the menu (the system's program for a page, the Artifacts pane for an
    /// image).
    other: bool,
    /// An image's entry for the system's program, after the Artifacts pane's.
    default_app: bool,
}

/// The split button: "Open in View" and, joined to it by a thin line, a ▾ that opens the menu
/// of the other ways (the system's program for a page; the Artifacts pane and the system's
/// program for an image). Returns what was pressed.
fn open_split(ui: &mut Ui, title: &str, alternate: Alternate) -> SplitPressed {
    let mut pressed = SplitPressed::default();
    // A plain `horizontal` asks the row for all the width left in it, so it never moves to the
    // next line and its end can run past the card's edge. So the width the two parts need is
    // measured in an invisible pass and that is the width asked of the row: when it does not
    // fit, the split button goes to the next line as one piece.
    let mut measure = ui.new_child(
        UiBuilder::new()
            .id_salt("open-split-measure")
            .max_rect(Rect::from_min_size(
                ui.cursor().min,
                vec2(SPLIT_MEASURE_WIDTH, CONTROL_COMPACT),
            ))
            .layout(Layout::left_to_right(Align::Center))
            .sizing_pass()
            .invisible(),
    );
    split_parts(&mut measure);
    let width = measure.min_rect().width().ceil() + 1.0;
    let height = ui.spacing().interact_size.y.max(CONTROL_COMPACT);
    ui.allocate_ui_with_layout(
        vec2(width, height),
        Layout::left_to_right(Align::Center),
        |ui| {
            let (main, caret) = split_parts(ui);
            accessible(&main, &format!("Open {title} in View"));
            pressed.view = main.clicked();
            let caret = labeled(caret, &format!("More ways to open {title}"));
            egui::Popup::menu(&caret).show(|ui| {
                let button = ui.button(icons::with_icon(
                    feature_icon(FeatureId::Browser),
                    VIEW_LABEL,
                ));
                accessible(&button, VIEW_LABEL);
                if button.clicked() {
                    pressed.view = true;
                    ui.close();
                }
                let (icon, label, name) = match alternate {
                    Alternate::DefaultApp => (
                        icons::ARROW_SQUARE_OUT,
                        enlarged::OPEN_LABEL,
                        format!("Open {title} in default app"),
                    ),
                    Alternate::Artifacts => {
                        (icons::PACKAGE, ARTIFACTS_LABEL, ARTIFACTS_LABEL.to_owned())
                    }
                };
                let button = ui.button(icons::with_icon(icon, label));
                accessible(&button, &name);
                if button.clicked() {
                    pressed.other = true;
                    ui.close();
                }
                if alternate == Alternate::Artifacts {
                    let button = ui.button(icons::with_icon(
                        icons::ARROW_SQUARE_OUT,
                        enlarged::OPEN_LABEL,
                    ));
                    accessible(&button, &format!("Open {title} in default app"));
                    if button.clicked() {
                        pressed.default_app = true;
                        ui.close();
                    }
                }
            });
        },
    );
    pressed
}

#[cfg(test)]
mod tests;
