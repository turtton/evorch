//! The rows of a compaction in a conversation: one line with a label in the middle between two
//! rules, and no background.
//!
//! A live row stands for an operation that runs or ended without a committed row: the
//! spinner and the time while it works, and a mark when it did not complete; the text of a
//! model-written summary, as it is written, is in the block the row opens. The committed row of
//! a successful compaction is drawn as the row that replaces it: what happened in one line, and
//! a block of details below it that stays closed until the label is pressed, which holds the
//! summary and the facts of the replacement. The summary is plain text, never rendered as
//! Markdown.
use web_time::Instant;

use egui::epaint::RectShape;
use egui::{
    Align, Color32, Label, Layout, Rect, RichText, Role, Sense, Shape, Stroke, TextWrapMode, Ui,
    UiBuilder, WidgetInfo, WidgetText,
};
use workbench_protocol::{
    namespaces::conversation::CompactionPath,
    views::{CommittedMessage, CompactionOrigin, CompactionView, MessageContent},
};

use super::cards::{Env, running_mark, status_mark};
use super::{ViewAnchor, content_text};
use crate::core_client::live_compaction::{LiveCompaction, Phase};
use crate::core_client::tool_activity::format_time;
use crate::theme::icons;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{block_frame, copy_id_button, row_fill};

/// The text a successful provider-side compaction records in place of a summary: the provider
/// returns the new context as an opaque result, so there is no summary to show.
const PROVIDER_SIDE_SUMMARY: &str = "[provider-side API compaction]";

/// A summary or a live text taller than this scrolls inside its card.
const TEXT_MAX_HEIGHT: f32 = 240.0;

/// Tokens as the card names them: `182K`, `1.2M`, `840`.
fn tokens(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..1_000_000 => format!("{}K", (count + 500) / 1_000),
        _ => format!("{:.1}M", count as f64 / 1_000_000.0),
    }
}

fn reason(origin: CompactionOrigin) -> String {
    match origin {
        CompactionOrigin::Automatic => "automatic".into(),
        CompactionOrigin::Manual => "manual".into(),
        CompactionOrigin::Agent => "agent".into(),
        CompactionOrigin::ModelSwitch => "model switch".into(),
        CompactionOrigin::Idle { delay_minutes } => format!("while idle ({delay_minutes} min)"),
    }
}

/// What the closed card says besides its title: why, and how much smaller the context became.
fn facts(view: &CompactionView) -> String {
    format!(
        "{} \u{b7} {} \u{2192} {} tokens",
        reason(view.origin),
        tokens(view.tokens_before),
        tokens(view.tokens_after)
    )
}

/// The hover text of an idle card. It says when the compaction is planned from, which is the
/// last request, and that it waits for an idle conversation. The minutes are the configured
/// delay, not a time measured.
pub(super) const IDLE_HINT: &str = "Compacted while the conversation waited for input, before its prompt cache expired. The delay is counted from the last request.";

/// The height of the one line a compaction takes, and the room kept above and below it.
const ROW_HEIGHT: f32 = 20.0;
const ROW_MARGIN: f32 = 6.0;

/// The opacity of the rules either side of the label.
const RULE_OPACITY: f32 = 0.35;

/// One piece of the label in the middle of a compaction's row, left to right.
enum Part<'a> {
    /// The name with its glyph, heavier than the rest. Assistive technology reads `name` alone.
    Title {
        glyph: &'a str,
        name: &'a str,
        color: Color32,
    },
    Muted(String),
    /// The turning mark of an operation that runs.
    Spinner,
    /// A mark of how an operation ended, named `name`.
    Mark {
        glyph: &'static str,
        color: Color32,
        name: &'static str,
    },
    /// Whether what the row folds is open.
    Caret(bool),
}

fn title_text(glyph: &str, name: &str, color: Color32) -> RichText {
    medium(icons::with_icon(glyph, name))
        .size(FONT_SMALL)
        .color(color)
}

fn caret_text(open: bool) -> RichText {
    muted(if open {
        icons::CARET_DOWN
    } else {
        icons::CARET_RIGHT
    })
}

fn text_width(ui: &Ui, text: RichText) -> f32 {
    WidgetText::from(text)
        .into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Body,
        )
        .size()
        .x
}

fn part_width(ui: &Ui, part: &Part<'_>) -> f32 {
    match part {
        Part::Title { glyph, name, color } => text_width(ui, title_text(glyph, name, *color)),
        Part::Muted(text) => text_width(ui, muted(text.as_str())),
        Part::Spinner => text_width(ui, RichText::new(icons::CIRCLE_NOTCH)),
        Part::Mark { glyph, .. } => text_width(ui, RichText::new(*glyph)),
        Part::Caret(open) => text_width(ui, caret_text(*open)),
    }
}

fn draw_part(ui: &mut Ui, part: &Part<'_>) {
    match part {
        Part::Title { glyph, name, color } => {
            let label = ui.add(Label::new(title_text(glyph, name, *color)).selectable(false));
            label.widget_info(|| WidgetInfo::labeled(Role::Label, true, *name));
        }
        Part::Muted(text) => {
            ui.add(Label::new(muted(text.as_str())).selectable(false));
        }
        Part::Spinner => running_mark(ui),
        Part::Mark { glyph, color, name } => status_mark(ui, glyph, *color, name),
        Part::Caret(open) => {
            ui.add(Label::new(caret_text(*open)).selectable(false));
        }
    }
}

/// A compaction as one line: a rule, the label, a rule. `foldable` is whether pressing the label
/// opens something, which is then `Some` of whether it is open now; the label shows the hover
/// of a row where it can be pressed. `hint` is said while the pointer is on the label.
fn centred_row(
    ui: &mut Ui,
    id: egui::Id,
    parts: &[Part<'_>],
    foldable: Option<bool>,
    hint: Option<&str>,
) -> egui::Response {
    let gap = SP_1;
    let content = parts.iter().map(|part| part_width(ui, part)).sum::<f32>()
        + gap * parts.len().saturating_sub(1) as f32;
    let width = ui.available_width();
    let (outer, _) = ui.allocate_exact_size(
        egui::vec2(width, ROW_HEIGHT + 2.0 * ROW_MARGIN),
        Sense::hover(),
    );
    let band = outer.shrink2(egui::vec2(0.0, ROW_MARGIN));
    let label = Rect::from_center_size(
        band.center(),
        egui::vec2((content + 2.0 * SP_2).min(width), ROW_HEIGHT),
    );
    let background = ui.painter().add(Shape::Noop);
    let mut inner = ui.new_child(
        UiBuilder::new()
            .max_rect(label.shrink2(egui::vec2(SP_2, 0.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
    inner.set_clip_rect(ui.clip_rect().intersect(label));
    inner.spacing_mut().item_spacing.x = gap;
    for part in parts {
        draw_part(&mut inner, part);
    }
    let response = ui.interact(
        label,
        id,
        if foldable.is_some() {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if foldable.is_some() {
        let fill = row_fill(ui, id, response.hovered(), false);
        ui.painter()
            .set(background, RectShape::filled(label, R_SM, fill));
    }
    let rule = Stroke::new(
        STATUS_STROKE,
        palette().TEXT_MUTED.gamma_multiply(RULE_OPACITY),
    );
    let y = band.center().y;
    let room = SP_2;
    if label.left() - room > band.left() {
        ui.painter()
            .hline(band.left()..=label.left() - room, y, rule);
    }
    if label.right() + room < band.right() {
        ui.painter()
            .hline(label.right() + room..=band.right(), y, rule);
    }
    match hint {
        Some(hint) => response.on_hover_text(hint),
        None => response,
    }
}

/// The name a pressable label has for assistive technology, and whether it is open.
fn name_toggle(ui: &Ui, response: &egui::Response, open: bool) {
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Details"));
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_expanded(open));
}

/// The committed row of a successful compaction: its line, and below it, once pressed, a block
/// with the details.
pub(super) fn card(ui: &mut Ui, env: &mut Env<'_, '_>, message: &CommittedMessage) {
    let Some(view) = &message.compaction else {
        return;
    };
    let idle = matches!(view.origin, CompactionOrigin::Idle { .. });
    // Keyed by the row: this card is the one the live card of the operation handed over to.
    let id = egui::Id::unique(("compaction-open", message.run.as_str(), message.index.get()));
    ui.push_id(id, |ui| {
        let open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
        let glyph = if idle {
            icons::MOON
        } else {
            icons::ARROWS_IN_LINE_VERTICAL
        };
        let parts = [
            Part::Title {
                glyph,
                name: "Context compacted",
                color: palette().TEXT,
            },
            Part::Muted(facts(view)),
            Part::Caret(open),
        ];
        let row = centred_row(
            ui,
            id.with("row"),
            &parts,
            Some(open),
            idle.then_some(IDLE_HINT),
        );
        name_toggle(ui, &row, open);
        if row.clicked() {
            ui.data_mut(|data| data.insert_temp(id, !open));
        }
        if open {
            block_frame(6).show(ui, |ui| {
                ui.set_width(ui.available_width());
                details(ui, env, message, view);
            });
        }
    });
}

/// The part a person opens: the facts of the replacement, and the summary. Its text is read
/// only when this is drawn.
fn details(ui: &mut Ui, env: &mut Env<'_, '_>, message: &CommittedMessage, view: &CompactionView) {
    ui.add(
        Label::new(muted(format!(
            "Messages {}\u{2013}{} summarized at {}% of a {}-token window",
            view.range_start,
            view.range_end,
            view.threshold_percent,
            tokens(view.context_window_tokens)
        )))
        .wrap(),
    );
    ui.horizontal(|ui| {
        ui.add(Label::new(muted("Checkpoint saved")).selectable(false));
        // A cut id is not the checkpoint's id, so it is not offered for copying.
        if view.checkpoint_id_truncated {
            ui.add(Label::new(muted("(id too long to copy)")).selectable(false));
        } else if !view.checkpoint_id.is_empty() {
            copy_id_button(ui, "Copy checkpoint ID", &view.checkpoint_id);
        }
    });
    if matches!(&message.content, MessageContent::Inline { text } if text.is_empty()) {
        return;
    }
    let Some(text) = content_text(ui, env.bodies, env.cache, &message.content, env.effects) else {
        return;
    };
    if text == PROVIDER_SIDE_SUMMARY {
        ui.add(Label::new(muted(text)).wrap());
        return;
    }
    ui.add(Label::new(muted("Summary")).selectable(false));
    egui::ScrollArea::vertical()
        .id_salt("compaction-summary")
        .max_height(TEXT_MAX_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.add(Label::new(muted(text)).wrap());
        });
}

/// Draws the cards of the operations that run or ended without a committed row, after the
/// committed ones. True while a running card's header is in view and has to be redrawn as its
/// time and mark advance.
pub(super) fn live(
    ui: &mut Ui,
    cards: &[&LiveCompaction],
    now: Instant,
    view: &mut ViewAnchor,
) -> bool {
    let mut ticking = false;
    for card in cards {
        let top = ui.cursor().min.y;
        ticking |= live_card(ui, card, now);
        view.visit(
            format!("compaction {}/{}", card.run, card.operation),
            top,
            ui.cursor().min.y,
            true,
        );
        ui.add_space(SP_1);
    }
    ticking
}

fn live_card(ui: &mut Ui, card: &LiveCompaction, now: Instant) -> bool {
    let mut in_view = false;
    ui.push_id(
        ("compaction-card", card.run.as_str(), &card.operation),
        |ui| {
            let (name, color) = match &card.phase {
                Phase::Running {
                    mode: Some(CompactionPath::ModelSummary),
                    ..
                } => ("Summarizing context\u{2026}", palette().TEXT),
                Phase::Running { .. } => ("Compacting context\u{2026}", palette().TEXT),
                Phase::Completed => ("Context compacted", palette().TEXT),
                Phase::DidNotComplete => {
                    ("Context compaction did not complete", palette().WARNING_FG)
                }
            };
            // What a running operation has written so far is what its row opens onto.
            let preview = match &card.phase {
                Phase::Running {
                    preview,
                    preview_truncated,
                    ..
                } if !preview.is_empty() => Some(if *preview_truncated {
                    format!("\u{2026}{preview}")
                } else {
                    preview.clone()
                }),
                _ => None,
            };
            let open_id = ui.scope_id().with("open");
            let open = preview
                .as_ref()
                .map(|_| ui.data(|data| data.get_temp::<bool>(open_id).unwrap_or(false)));
            let mut parts = vec![Part::Title {
                glyph: icons::ARROWS_IN_LINE_VERTICAL,
                name,
                color,
            }];
            match card.phase {
                Phase::Running { .. } => parts.push(Part::Spinner),
                Phase::Completed => {}
                Phase::DidNotComplete => parts.push(Part::Mark {
                    glyph: icons::WARNING,
                    color: palette().WARNING_FG,
                    name: "Not completed",
                }),
            }
            if let Some(time) = card.time(now) {
                parts.push(Part::Muted(format_time(time)));
            }
            if let Some(open) = open {
                parts.push(Part::Caret(open));
            }
            let hint = card.from_snapshot.then_some("Time observed by this window");
            let row_id = ui.scope_id().with("row");
            let row = centred_row(ui, row_id, &parts, open, hint);
            in_view = ui.is_rect_visible(row.rect);
            if let Some(open) = open {
                name_toggle(ui, &row, open);
                if row.clicked() {
                    ui.data_mut(|data| data.insert_temp(open_id, !open));
                }
                if let Some(shown) = preview.filter(|_| open) {
                    block_frame(6).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_salt("compaction-preview")
                            .max_height(TEXT_MAX_HEIGHT)
                            .stick_to_bottom(true)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.add(Label::new(muted(shown)).wrap());
                            });
                    });
                }
            }
        },
    );
    card.running() && in_view
}
