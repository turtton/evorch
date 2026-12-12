//! The live page shown enlarged: one modal of the window that takes the place of the card's
//! frame while the page runs. It is the same page the card ran (nothing is read again and no
//! second page is made); only where it is drawn changes.
//!
//! What the person does in the modal is not acted on in the frame it is seen in. Whether
//! something else (a popup, another modal, the stop dialog) took the screen in that same frame
//! cannot be known while the modal is drawn: the layers drawn after it, and the pass in which
//! a popup closes, have not happened yet. So the modal only *records* the page's input and what
//! the person asked of the modal, and the next frame *settles* it ([`open`]): the record is
//! acted on only if the modal was on top and nothing else had appeared in the frame it was
//! made in. A record belongs to that frame and to the page enlarged then, is never settled in
//! the frame it was made in (a frame may have several passes), and is used at most once.
use egui::{
    Align, Event, FontId, Label, LayerId, Layout, Modal, Order, Popup, Rect, RichText, Sense, Ui,
    Vec2, pos2, vec2,
};

use super::{Effect, Env, OpenArtifact, paint_contained, paint_face, place_below};
use crate::core_client::features::browser::page_size_for;
use crate::core_client::inline_live::{
    Declared, InlineSignal, InlineView, PageSize, PageSurface, Stage, inline_page_has_focus,
};
use crate::theme::icons;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{accessible, ghost, icon_button, surface_frame};

/// What the modal offers on a page that was lost. One place to change the word.
const REOPEN_LABEL: &str = "Open again";
/// What hands a page to the system's program for HTML, in the header and in the menus.
pub(super) const OPEN_LABEL: &str = "Open in default app";

/// How far the modal keeps from the window's edge, on each side.
const WINDOW_MARGIN: f32 = 24.0;
/// What the modal's frame takes of its outer size on each side: the margin and the line.
const FRAME_INSET: f32 = SP_3 + 1.0;
const HEADER_HEIGHT: f32 = ROW_DENSE;

fn modal_id() -> egui::Id {
    egui::Id::unique("core-enlarged-page")
}

fn modal_layer() -> LayerId {
    LayerId::new(Order::Foreground, modal_id())
}

fn pending_key() -> egui::Id {
    egui::Id::unique("core-enlarged-page-pending")
}

/// The area the page takes in the modal when the window's drawing area is `content`.
fn page_area(content: Rect) -> Vec2 {
    let inner = (content.size() - Vec2::splat(2.0 * (WINDOW_MARGIN + FRAME_INSET))).max(Vec2::ZERO);
    vec2(inner.x, (inner.y - HEADER_HEIGHT - SP_2).max(0.0))
}

/// The size the modal lays the page out at in this window.
pub(super) fn page_size(ctx: &egui::Context) -> PageSize {
    let area = page_area(ctx.content_rect());
    page_size_for(ctx, area.x, area.y)
}

/// What a frame recorded, to be settled by the next.
#[derive(Clone, Default)]
struct Pending {
    /// The frame the record was made in (`Context::cumulative_frame_nr`).
    frame: u64,
    /// The page that was enlarged then.
    epoch: u64,
    /// The foreground layers that were on screen when the frame began.
    before: Vec<LayerId>,
    /// A popup was open when the modal was drawn.
    popup_open: bool,
    /// A foreground layer was on screen in an earlier pass of this frame that was not before it:
    /// a popup that opened and closed there is no longer on screen in the last pass.
    appeared: bool,
    events: Vec<Event>,
    surface: Option<PageSurface>,
    close: bool,
    reopen: bool,
    /// "Open in default app" in the header.
    open: bool,
}

impl Pending {
    fn has_content(&self) -> bool {
        !self.events.is_empty() || self.close || self.reopen || self.open
    }
}

/// What a record that stands is to do. The close and the reopen go out in the first pass that
/// sees them; the page's input goes in the first pass in which the page is in view (a pass
/// that is to be thrown away is not), each only once.
#[derive(Clone)]
struct Committed {
    events: Vec<Event>,
    surface: Option<PageSurface>,
    close: bool,
    reopen: bool,
    open: bool,
}

/// What the record of the frame before came to, for the frame being drawn.
#[derive(Clone, Default)]
struct Due {
    /// The frame it is to be acted on in.
    frame: u64,
    /// Something was in the way, or the record is not about this page: it is thrown away, and
    /// with it the page's keyboard.
    dropped: bool,
    committed: Option<Committed>,
}

fn due_key() -> egui::Id {
    egui::Id::unique("core-enlarged-page-due")
}

/// The foreground layers that were on screen in the last pass, other than the modal and what
/// belongs to it.
fn foreground_layers(ctx: &egui::Context) -> Vec<LayerId> {
    ctx.memory(|memory| {
        let areas = memory.areas();
        memory
            .layer_ids()
            .filter(|layer| layer.order == Order::Foreground)
            .filter(|layer| *layer != modal_layer())
            .filter(|layer| areas.parent_layer(*layer) != Some(modal_layer()))
            .filter(|layer| areas.visible_last_frame(layer))
            .collect()
    })
}

/// Whether the record `pending` of the frame before may be acted on in this frame.
fn stands(ctx: &egui::Context, pending: &Pending, frame: u64, epoch: u64) -> bool {
    let next_frame = pending.frame + 1 == frame;
    let same_page = pending.epoch == epoch;
    let on_top = ctx.memory(|memory| memory.top_modal_layer()) == Some(modal_layer());
    let clear = !pending.popup_open && !Popup::is_any_open(ctx);
    let appeared = pending.appeared
        || foreground_layers(ctx)
            .iter()
            .any(|layer| !pending.before.contains(layer));
    next_frame && same_page && on_top && clear && !appeared
}

/// Called every pass before the modal is drawn. The first pass of a frame settles the record of
/// the frame before and starts the record of this one; the passes after it find both done.
/// True when what was recorded is thrown away.
fn open(ctx: &egui::Context, epoch: u64) -> bool {
    let frame = ctx.cumulative_frame_nr();
    let earlier = ctx.data_mut(|data| match data.get_temp::<Pending>(pending_key()) {
        Some(pending) if pending.frame < frame => {
            data.remove_temp::<Pending>(pending_key());
            Some(pending)
        }
        _ => None,
    });
    if let Some(pending) = earlier {
        let due = if !pending.has_content() {
            Due::default()
        } else if stands(ctx, &pending, frame, epoch) {
            Due {
                frame,
                dropped: false,
                committed: Some(Committed {
                    events: pending.events,
                    surface: pending.surface,
                    close: pending.close,
                    reopen: pending.reopen,
                    open: pending.open,
                }),
            }
        } else {
            Due {
                frame,
                dropped: true,
                committed: None,
            }
        };
        ctx.data_mut(|data| data.insert_temp(due_key(), due));
    }
    let started = ctx.data(|data| {
        data.get_temp::<Pending>(pending_key())
            .is_some_and(|pending| pending.frame == frame && pending.epoch == epoch)
    });
    if started {
        let now = foreground_layers(ctx);
        ctx.data_mut(|data| {
            let pending = data.get_temp_mut_or_default::<Pending>(pending_key());
            pending.appeared |= now.iter().any(|layer| !pending.before.contains(layer));
        });
    } else {
        let before = foreground_layers(ctx);
        let popup_open = Popup::is_any_open(ctx);
        ctx.data_mut(|data| {
            data.insert_temp(
                pending_key(),
                Pending {
                    frame,
                    epoch,
                    before,
                    popup_open,
                    ..Pending::default()
                },
            )
        });
    }
    ctx.data(|data| {
        data.get_temp::<Due>(due_key())
            .is_some_and(|due| due.frame == frame && due.dropped)
    })
}

/// What this pass is to act on of what the frame before recorded: each part only once.
fn take_due(ctx: &egui::Context, in_view: bool) -> Option<Committed> {
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|data| {
        let due = data.get_temp_mut_or_default::<Due>(due_key());
        if due.frame != frame {
            return None;
        }
        let committed = due.committed.as_mut()?;
        let mut out = Committed {
            events: Vec::new(),
            surface: None,
            close: std::mem::take(&mut committed.close),
            reopen: std::mem::take(&mut committed.reopen),
            open: std::mem::take(&mut committed.open),
        };
        if in_view {
            out.events = std::mem::take(&mut committed.events);
            out.surface = committed.surface.take();
        }
        Some(out)
    })
}

/// Adds what the modal saw in this pass to the record of the frame; a frame that recorded
/// anything is followed by one that settles it.
fn record(ctx: &egui::Context, note: impl FnOnce(&mut Pending)) {
    let content = ctx.data_mut(|data| {
        let pending = data.get_temp_mut_or_default::<Pending>(pending_key());
        note(pending);
        pending.has_content()
    });
    if content {
        ctx.request_repaint();
    }
}

/// What an enlarged card shows in its own frame: the picture it had, dimmed, and why.
fn hold_place(ui: &mut Ui, view: InlineView<'_>, height: f32) {
    let (frame, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    ui.painter()
        .rect_filled(frame, R_SM, palette().SURFACE_RAISED);
    if let Some(still) = view.still {
        paint_contained(ui, frame, still, egui::Color32::from_gray(80));
    }
    ui.painter().text(
        frame.center(),
        egui::Align2::CENTER_CENTER,
        "Enlarged",
        egui::FontId::proportional(FONT_SMALL),
        palette().TEXT_MUTED,
    );
}

/// What the modal saw in one pass.
struct Seen {
    close: bool,
    reopen: bool,
    open: bool,
    surface: Option<PageSurface>,
    events: Vec<Event>,
    visible: bool,
    focused: bool,
    viewport: PageSize,
}

/// The width `text` takes on one line.
fn width_of(ui: &Ui, text: impl Into<egui::WidgetText>) -> f32 {
    text.into()
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Body,
        )
        .size()
        .x
}

/// What the mark of a live page takes beside its word: the padding on both sides, the dot and
/// the gap after it.
const BADGE_CHROME: f32 = 2.0 * SP_2 - 2.0 + 6.0 + SP_1;

fn badge_size(ui: &Ui) -> Vec2 {
    let word = ui.painter().layout_no_wrap(
        "Live".to_owned(),
        FontId::proportional(FONT_BADGE),
        palette().RUNNING,
    );
    vec2(word.size().x + BADGE_CHROME, 16.0)
}

/// The mark of a page that runs: a dot and "Live" in a pill.
fn live_badge(ui: &mut Ui) {
    let size = badge_size(ui);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, "Live"));
    let colour = palette().RUNNING;
    let painter = ui.painter();
    painter.rect_filled(rect, R_PILL, colour.gamma_multiply(0.14));
    let pad = SP_2 - 1.0;
    painter.circle_filled(pos2(rect.left() + pad + 3.0, rect.center().y), 3.0, colour);
    painter.text(
        pos2(rect.left() + pad + 6.0 + SP_1, rect.center().y),
        egui::Align2::LEFT_CENTER,
        "Live",
        FontId::proportional(FONT_BADGE),
        colour,
    );
}

/// The modal's header, `width` wide: the close button keeps its place at the right end, the
/// default-app button is beside it, and what is left of the row goes to the title and the hint,
/// which are cut short with an ellipsis when they do not both fit. Says whether the close button
/// and the default-app button were pressed.
fn header(
    ui: &mut Ui,
    width: f32,
    request: &OpenArtifact,
    live: bool,
    keys_to_page: bool,
) -> (bool, bool) {
    let (row, _) = ui.allocate_exact_size(vec2(width, HEADER_HEIGHT), Sense::hover());
    let side = ROW_DENSE - SP_1;
    let close = Rect::from_center_size(
        pos2(row.right() - side / 2.0, row.center().y),
        vec2(side, side),
    );
    let closed = ui
        .scope_builder(egui::UiBuilder::new().max_rect(close), |ui| {
            icon_button(ui, icons::X, "Close enlarged view").clicked()
        })
        .inner;
    let gap = ui.spacing().item_spacing.x;
    let external = close.translate(vec2(-(side + gap), 0.0));
    let opened = ui
        .scope_builder(egui::UiBuilder::new().max_rect(external), |ui| {
            icon_button(
                ui,
                icons::ARROW_SQUARE_OUT,
                &format!("Open {} in default app", request.title),
            )
            .on_hover_text(OPEN_LABEL)
            .clicked()
        })
        .inner;

    let left = Rect::from_min_max(row.min, pos2(external.left() - gap, row.max.y));
    let title = medium(request.title.as_str()).color(palette().TEXT);
    let kind = muted(&request.media_type).size(FONT_SMALL);
    let hint = muted(if keys_to_page {
        "Keys go to the page \u{b7} Esc too"
    } else {
        "Esc to close"
    })
    .size(FONT_SMALL);
    let icon = RichText::new(icons::FILE_HTML).color(palette().TEXT_MUTED);
    let badge = if live { badge_size(ui).x + gap } else { 0.0 };
    let fixed =
        width_of(ui, icon.clone()) + gap + width_of(ui, kind.clone()) + gap + badge + 2.0 * gap;
    let (title_width, hint_width) = (width_of(ui, title.clone()), width_of(ui, hint.clone()));
    let room = (left.width() - fixed).max(0.0);
    let scale = if title_width + hint_width > room {
        room / (title_width + hint_width)
    } else {
        1.0
    };
    let (title_width, hint_width) = (title_width * scale, hint_width * scale);

    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(left)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            ui.label(icon);
            ui.allocate_ui_with_layout(
                vec2(title_width, HEADER_HEIGHT),
                Layout::left_to_right(Align::Center),
                |ui| ui.add(Label::new(title).truncate()),
            );
            ui.label(kind);
            if live {
                live_badge(ui);
            }
        },
    );
    let hint_rect = Rect::from_min_max(
        pos2(left.right() - hint_width, row.top()),
        pos2(left.right(), row.bottom()),
    );
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(hint_rect)
            .layout(Layout::right_to_left(Align::Center)),
        |ui| ui.add(Label::new(hint).truncate()),
    );
    (closed, opened)
}

/// The card of an enlarged page: its frame keeps its place, and the modal shows the page.
pub(super) fn show(
    ui: &mut Ui,
    env: &mut Env<'_, '_>,
    request: &OpenArtifact,
    height: f32,
    view: InlineView<'_>,
) {
    hold_place(ui, view, height);
    let title = request.title.as_str();
    let ctx = ui.ctx().clone();
    let dropped = open(&ctx, view.epoch);
    // A modal that was not on screen a pass ago is still being measured: the person has not seen it,
    // so what arrives in that pass is not for it.
    let on_screen = ctx.memory(|memory| memory.areas().visible_last_frame(&modal_layer()));
    let area = page_area(ctx.content_rect());
    let live = view.stage == Stage::Live;

    let modal = Modal::new(modal_id())
        .backdrop_color(palette().OVERLAY)
        .frame(surface_frame(palette().SURFACE_RAISED))
        .show(&ctx, |ui| {
            ui.set_min_size(vec2(area.x, HEADER_HEIGHT + SP_2 + area.y));
            ui.spacing_mut().item_spacing.y = 0.0;
            let keys_to_page = inline_page_has_focus(ui.ctx());
            let (closed, opened) = header(ui, area.x, request, live, keys_to_page);
            ui.add_space(SP_2);
            let sense = if live {
                Sense::click_and_drag()
            } else {
                Sense::hover()
            };
            let (frame, response) = ui.allocate_exact_size(area, sense);
            if dropped {
                response.surrender_focus();
            }
            let face = paint_face(ui, title, view, frame, &response);
            let reopen = matches!(view.stage, Stage::Lost(_)) && {
                let again = ui.place(place_below(frame, face.label_bottom), ghost(REOPEN_LABEL));
                accessible(&again, REOPEN_LABEL);
                again.clicked()
            };
            // What is seen is recorded whether or not this pass is in view: a pass that is to be
            // thrown away is not, and the only pass that has the input is the first.
            let (surface, events) = if live {
                ui.input(|input| {
                    (
                        Some(PageSurface {
                            rect: frame,
                            hovered: response.hovered() && face.focused,
                            time: input.time,
                            hover_pos: input.pointer.hover_pos(),
                        }),
                        input.events.clone(),
                    )
                })
            } else {
                (None, Vec::new())
            };
            let escape =
                ui.input(|input| input.key_pressed(egui::Key::Escape) && input.modifiers.is_none());
            Seen {
                close: closed || (escape && !face.focused),
                reopen,
                open: opened,
                surface,
                events,
                visible: face.visible,
                focused: face.focused,
                viewport: page_size_for(ui.ctx(), frame.width(), frame.height()),
            }
        });

    let name = format!("{title} (enlarged)");
    modal
        .response
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Dialog, true, &name));
    let seen = modal.inner;
    let close = seen.close || modal.backdrop_response.clicked();
    if on_screen {
        record(&ctx, |pending| {
            pending.events.extend(seen.events);
            pending.surface = seen.surface.or(pending.surface);
            pending.close |= close;
            pending.reopen |= seen.reopen;
            pending.open |= seen.open;
        });
    }

    let mut events = Vec::new();
    let mut surface = None;
    if let Some(committed) = take_due(&ctx, live && seen.visible) {
        if committed.reopen {
            env.effects.push(Effect::Inline(InlineSignal::Reopen));
        }
        if committed.open {
            env.effects.push(Effect::OpenInDefaultApp(request.clone()));
        }
        if committed.close {
            env.effects.push(Effect::Inline(InlineSignal::Shrink));
        }
        events = committed.events;
        surface = committed.surface;
    }
    env.effects
        .push(Effect::Inline(InlineSignal::Declared(Box::new(Declared {
            card: view.card.clone(),
            visible: seen.visible,
            focused: seen.focused && !dropped && seen.visible,
            surface,
            events,
            viewport: seen.viewport,
        }))));
}

#[cfg(test)]
mod tests;
