//! Drawing of the feature: the tab strip, the toolbar, the preview area with
//! its input, the source shown when no renderer can run the page, and the
//! bounded results (Capture, notices, inspection).
//!
//! Drawing changes state but sends nothing: what the user asked for is left in
//! `requests` and applied by the drive step, which holds the context to send
//! with.
use egui::{
    Align2, Color32, FontId, Rect, RichText, Sense, Stroke, load::SizedTexture, pos2, vec2,
};
use renderer_ipc::Viewport;

use crate::core_client::inline_live::{PageSize, focus_page};
use crate::theme::icons;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::{R_SM, SP_1, palette};
use crate::theme::widgets::{
    accessible, ghost, ghost_icon_button, icon_button, readable_selection, reason_label,
};

use super::{
    BrowserFeature, MIN_VIEWPORT, UiRequest,
    frame::{MAX_HEIGHT, MAX_WIDTH},
    input::Surface,
    mode::empty_state,
    preview::{Action, Capture, InspectKind, MAX_SOURCE_BYTES, Phase, Preview, PreviewId},
    view_image::ImageTab,
};

/// A visible part smaller than this does not count as shown (the area is
/// scrolled out or its header is closing).
const MIN_VISIBLE_PX: f32 = 8.0;
/// The least height of a page when results are shown under it, if the pane is not lower than
/// that: the rest of the pane scrolls.
const MIN_PAGE_HEIGHT: f32 = 200.0;
/// What a tab keeps for its close button, and the least it keeps for its name.
const TAB_CLOSE_WIDTH: f32 = 30.0;
/// A tab's width beyond its name (margins, stroke, the name's own padding, the close button),
/// the least it has and the height it takes beyond a button's.
const TAB_CHROME: f32 = 62.0;
const TAB_MIN_WIDTH: f32 = 72.0;
const TAB_HEIGHT_EXTRA: f32 = 6.0;
const TAB_MARGIN_X: i8 = 6;
const TAB_MIN_NAME: f32 = 40.0;

impl BrowserFeature {
    pub(super) fn draw(&mut self, ui: &mut egui::Ui) {
        self.select_default();
        for p in &mut self.previews {
            p.visible = false;
        }
        let inline = self.inline.as_ref().map(|inline| inline.preview);
        if let Some(notice) = &self.notice {
            reason_label(ui, palette().WARNING_FG, notice);
        }
        if self.previews.iter().all(|p| Some(p.id) == inline) && self.images.tabs.is_empty() {
            empty_state(ui, "Nothing is open");
            return;
        }
        let mut chosen = None;
        let mut closes = Vec::new();
        tab_strip(
            ui,
            &self.previews,
            inline,
            &self.images.tabs,
            self.selected,
            &mut chosen,
            &mut closes,
        );
        if chosen.is_some() {
            self.selected = chosen;
        }
        self.requests.extend(closes);
        let mut requests = Vec::new();
        if let Some(id) = self.selected.filter(|id| self.images.contains(*id)) {
            if let Some(open) = self.images.draw(ui, id, &mut requests) {
                let window = ui.ctx().clone();
                self.request_external_here(open, &window);
            }
        } else if let Some(idx) = self.selected.and_then(|id| self.index(id)) {
            draw_preview(ui, &mut self.previews[idx], &mut requests);
        }
        self.requests.extend(requests);
    }
}

/// The tabs of the pages (the live page of a card is none) and of the images, in the order
/// they were opened: each in a frame with its close button, the one shown joined to the area
/// under the strip, the others muted, as a browser draws them.
fn tab_strip(
    ui: &mut egui::Ui,
    pages: &[Preview],
    inline: Option<PreviewId>,
    images: &[ImageTab],
    selected: Option<PreviewId>,
    chosen: &mut Option<PreviewId>,
    closes: &mut Vec<UiRequest>,
) {
    let gap = std::mem::replace(&mut ui.spacing_mut().item_spacing.y, 0.0);
    let mut shown_tab: Option<Rect> = None;
    let most = ui.available_width();
    let strip = ui.horizontal_wrapped(|ui| {
        readable_selection(ui);
        let mut pages = pages.iter().filter(|p| Some(p.id) != inline).peekable();
        let mut images = images.iter().peekable();
        loop {
            let (id, title) = match (pages.peek(), images.peek()) {
                (Some(p), Some(i)) if p.id < i.id => (p.id, p.title.as_str()),
                (Some(_), Some(i)) => (i.id, i.open.title.as_str()),
                (Some(p), None) => (p.id, p.title.as_str()),
                (None, Some(i)) => (i.id, i.open.title.as_str()),
                (None, None) => break,
            };
            if pages.peek().is_some_and(|p| p.id == id) {
                pages.next();
            } else {
                images.next();
            }
            let on = selected == Some(id);
            let rect = tab(ui, id, title, on, most, chosen, closes);
            if on {
                shown_tab = Some(rect);
            }
        }
    });
    ui.spacing_mut().item_spacing.y = gap;
    // The line under the strip, cut where the tab shown joins the area.
    let y = strip.response.rect.bottom() - 0.5;
    let line = Stroke::new(1.0, palette().BORDER);
    let right = ui.max_rect().right();
    ui.painter()
        .hline(strip.response.rect.left()..=right, y, line);
    if let Some(rect) = shown_tab {
        ui.painter().hline(
            rect.left() + 1.0..=rect.right() - 1.0,
            y,
            Stroke::new(2.0, ui.visuals().panel_fill),
        );
    }
}

/// One tab: its name and its close button in a frame whose top corners are rounded, as wide as
/// its name needs and no wider than `most` (a longer name is cut, the close button stays beside
/// it). Returns where it is.
fn tab(
    ui: &mut egui::Ui,
    id: PreviewId,
    title: &str,
    selected: bool,
    most: f32,
    chosen: &mut Option<PreviewId>,
    closes: &mut Vec<UiRequest>,
) -> Rect {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let name_width = ui
        .painter()
        .layout_no_wrap(title.to_owned(), font, Color32::PLACEHOLDER)
        .size()
        .x;
    let width = (name_width + TAB_CHROME).clamp(TAB_MIN_WIDTH, most.max(TAB_MIN_WIDTH));
    let height = ui.spacing().interact_size.y + TAB_HEIGHT_EXTRA;
    let frame = egui::Frame::new()
        .corner_radius(egui::CornerRadius {
            nw: R_SM,
            ne: R_SM,
            sw: 0,
            se: 0,
        })
        .inner_margin(egui::Margin::symmetric(TAB_MARGIN_X, 2));
    let frame = if selected {
        frame
            .fill(ui.visuals().panel_fill)
            .stroke(Stroke::new(1.0, palette().BORDER))
    } else {
        frame
    };
    ui.allocate_ui_with_layout(
        vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            frame
                .show(ui, |ui| {
                    ui.set_min_width(width - 2.0 * f32::from(TAB_MARGIN_X) - 2.0);
                    // The frame shows which tab is selected: the label itself takes no fill.
                    ui.visuals_mut().selection.bg_fill = Color32::TRANSPARENT;
                    ui.spacing_mut().item_spacing.x = SP_1;
                    let name = if selected {
                        RichText::new(title)
                    } else {
                        muted(title)
                    };
                    let room = (ui.available_width() - TAB_CLOSE_WIDTH).max(TAB_MIN_NAME);
                    let picked = ui
                        .scope(|ui| {
                            ui.set_max_width(room);
                            ui.add(egui::Button::selectable(selected, name).truncate())
                        })
                        .inner;
                    if picked.clicked() {
                        *chosen = Some(id);
                    }
                    if icon_button(ui, icons::X, &format!("Close {title}")).clicked() {
                        closes.push(UiRequest::Close(id));
                    }
                })
                .response
                .rect
        },
    )
    .inner
}

/// The size a page is laid out at for an area `width` by `height` points: one CSS pixel per
/// point, never more than the page or the device's textures allow.
pub(in crate::core_client) fn viewport_for(
    ctx: &egui::Context,
    width: f32,
    height: f32,
) -> Viewport {
    let side = ctx.input(|i| i.max_texture_side) as u32;
    Viewport {
        width: (width.round() as u32).clamp(MIN_VIEWPORT, MAX_WIDTH.min(side.max(MIN_VIEWPORT))),
        height: (height.round() as u32).clamp(MIN_VIEWPORT, MAX_HEIGHT.min(side.max(MIN_VIEWPORT))),
    }
}

/// [`viewport_for`] as the cards name a size.
pub(in crate::core_client) fn page_size_for(
    ctx: &egui::Context,
    width: f32,
    height: f32,
) -> PageSize {
    let Viewport { width, height } = viewport_for(ctx, width, height);
    PageSize { width, height }
}

fn draw_preview(ui: &mut egui::Ui, p: &mut Preview, requests: &mut Vec<UiRequest>) {
    let id = p.id;
    let warn = palette().WARNING_FG;
    ui.horizontal_wrapped(|ui| {
        match &p.phase {
            Phase::Waiting => {
                ui.label(muted("Waiting to read the page…"));
            }
            Phase::Reading(_) => {
                ui.label(muted("Reading the page…"));
            }
            Phase::Starting | Phase::Opening => {
                ui.label(muted("Opening…"));
            }
            Phase::Lost(why) => {
                reason_label(ui, warn, why);
                if ui.add(ghost("Open again")).clicked() {
                    requests.push(UiRequest::Reopen(id));
                }
            }
            Phase::Unavailable(why) => {
                reason_label(ui, warn, why);
                if ui.add(ghost("Open again")).clicked() {
                    requests.push(UiRequest::Reopen(id));
                }
            }
            Phase::Open => {
                let capturing = matches!(p.capture, Capture::Receiving | Capture::Decoding(_));
                let capture = ui.add_enabled(
                    !capturing,
                    ghost(icons::with_icon(icons::CAMERA, "Capture")),
                );
                accessible(&capture, "Capture");
                if capture.clicked() {
                    requests.push(UiRequest::Do(id, Action::Capture));
                }
                if ghost_icon_button(ui, icons::BELL, "Notices").clicked() {
                    requests.push(UiRequest::Do(id, Action::Notices));
                }
                ui.menu_button("Inspect", |ui| {
                    for kind in InspectKind::ALL {
                        if ui.button(kind.label()).clicked() {
                            requests.push(UiRequest::Do(id, Action::Inspect(kind)));
                            ui.close();
                        }
                    }
                });
            }
        }
        // What the frames and the input report belongs with the tools, not under the page: the
        // page keeps the room the results leave.
        if let Some(status) = &p.status {
            reason_label(ui, warn, status);
        }
        match p.input.dropped() {
            0 => {}
            1 => {
                ui.label(muted("1 input was dropped"));
            }
            n => {
                ui.label(muted(format!("{n} inputs were dropped")));
            }
        }
    });

    // The page takes what is left of the pane, less what the results under it need. One CSS
    // pixel per frame pixel: the page is laid out at the size of the area in points, and
    // shown stretched over it on a denser display. A texture may not be larger than the
    // device allows (egui refuses it), so the page is never asked to be larger than that
    // either. The size is known before the page opens, so it opens at its area's size and is
    // not resized at once.
    let left = ui.available_size();
    let has_results = p.has_results();
    let height = if has_results {
        (left.y - p.trailing)
            .floor()
            .max(MIN_PAGE_HEIGHT.min(left.y.floor()))
    } else {
        left.y.floor()
    };
    let viewport = viewport_for(ui.ctx(), left.x.floor(), height);
    p.want_viewport = Some(viewport);
    let size = vec2(viewport.width as f32, viewport.height as f32);

    if let Phase::Unavailable(_) = p.phase {
        draw_source(ui, p);
    } else if matches!(p.phase, Phase::Opening | Phase::Open) {
        draw_page(ui, p, size);
    }

    // Only a pane with results measures them (an empty one would still be given the spacing
    // under the page): their height is what the page gives up from the next frame on.
    let trailing = if has_results {
        let results = ui.scope(|ui| draw_results(ui, p)).response.rect;
        results.height() + ui.spacing().item_spacing.y
    } else {
        0.0
    };
    if (trailing - p.trailing).abs() > 0.5 {
        p.trailing = trailing;
        ui.ctx().request_repaint();
    }
}

fn draw_page(ui: &mut egui::Ui, p: &mut Preview, size: egui::Vec2) -> Rect {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let clipped = rect.intersect(ui.clip_rect());
    p.visible = ui.is_visible()
        && clipped.is_positive()
        && clipped.width() >= MIN_VISIBLE_PX
        && clipped.height() >= MIN_VISIBLE_PX;

    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, Color32::WHITE);
    match p.picture.texture() {
        Some(texture) => {
            painter.image(
                texture.id(),
                rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        None => {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Waiting for the first frame…",
                FontId::proportional(14.0),
                palette().TEXT_MUTED,
            );
        }
    }

    if p.is_open() {
        forward_input(ui, p, rect, &response);
    }
    rect
}

/// What a page that no renderer can run shows instead: its source, bounded, as text.
fn draw_source(ui: &mut egui::Ui, p: &Preview) {
    let Some(source) = &p.source else { return };
    ui.label(muted("Showing the HTML source; it is not run here."));
    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
    egui::ScrollArea::both()
        .id_salt(("preview-source", p.id))
        .max_height(320.0)
        .auto_shrink([false, true])
        .show_rows(ui, row_height, source.lines.len(), |ui, rows| {
            for index in rows {
                ui.add(
                    egui::Label::new(egui::RichText::new(&source.lines[index]).monospace())
                        .wrap_mode(egui::TextWrapMode::Extend),
                );
            }
        });
    if source.cut {
        ui.label(muted(format!(
            "Showing the first {} KiB.",
            MAX_SOURCE_BYTES / 1024
        )));
    }
}

pub(in crate::core_client) use crate::core_client::inline_live::page_has_focus;

fn forward_input(ui: &mut egui::Ui, p: &mut Preview, rect: Rect, response: &egui::Response) {
    let focused = focus_page(ui, response, rect, false);
    if !focused && p.focused {
        p.translator.release_all(&mut p.input);
    }
    p.focused = focused;
    let css = match (p.shown, p.viewport) {
        (Some([w, h]), _) => vec2(w as f32, h as f32),
        (None, Some(viewport)) => vec2(viewport.width as f32, viewport.height as f32),
        _ => return,
    };
    let (events, time, hover_pos) = ui.input(|i| (i.events.clone(), i.time, i.pointer.hover_pos()));
    let surface = Surface {
        rect,
        css,
        hovered: response.hovered(),
        focused,
        time,
        hover_pos,
    };
    p.translator.translate(&events, &surface, &mut p.input);
}

fn draw_results(ui: &mut egui::Ui, p: &Preview) {
    match &p.capture {
        Capture::Receiving => {
            ui.label(muted("Receiving the capture…"));
        }
        Capture::Decoding(_) => {
            ui.label(muted("Decoding the capture…"));
        }
        Capture::Failed(why) => {
            reason_label(ui, palette().WARNING_FG, why);
        }
        Capture::Idle => {}
    }
    if let Some(texture) = p.capture_picture.texture() {
        egui::CollapsingHeader::new(medium("Captured image"))
            .id_salt(("capture", p.id))
            .default_open(true)
            .show(ui, |ui| {
                let width = ui.available_width();
                ui.add(
                    egui::Image::new(SizedTexture::from_handle(texture))
                        .max_width(width)
                        .maintain_aspect_ratio(true),
                );
            });
    }
    if let Some(notices) = &p.notices {
        egui::CollapsingHeader::new(medium("Page notices"))
            .id_salt(("notices", p.id))
            .default_open(true)
            .show(ui, |ui| {
                if notices.blocked.is_empty() && notices.dialogs.is_empty() {
                    ui.label(muted("No notices"));
                }
                for line in &notices.blocked {
                    ui.label(format!("Blocked: {line}"));
                }
                for line in &notices.dialogs {
                    ui.label(format!("Dialog: {line}"));
                }
                if notices.truncated {
                    ui.label(muted("… (some were left out)"));
                }
            });
    }
    if let Some(inspection) = &p.inspection {
        egui::CollapsingHeader::new(medium(format!("Inspection: {}", inspection.label)))
            .id_salt(("inspection", p.id))
            .default_open(true)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(240.0)
                    .id_salt(("inspection-scroll", p.id))
                    .show(ui, |ui| {
                        ui.monospace(&inspection.text);
                    });
                if inspection.truncated {
                    ui.label(muted("… (the result was cut off)"));
                }
            });
    }
}
