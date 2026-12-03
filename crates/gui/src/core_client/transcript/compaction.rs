//! The cards of a compaction in a conversation, in the manner of a tool call's card.
//!
//! A live card stands for an operation that runs or ended without a committed row: the
//! spinner and the time while it works, the text of a model-written summary as it is written,
//! and a mark when it did not complete. The committed row of a successful compaction is drawn
//! as the card that replaces it: what happened in one line, and a `Details` part that stays
//! closed until pressed, which holds the summary and the facts of the replacement. The
//! summary is plain text, never rendered as Markdown.
use std::time::Instant;

use egui::{Align, Label, Layout, RichText, Sense, Ui, WidgetInfo, WidgetType};
use workbench_protocol::{
    namespaces::conversation::CompactionPath,
    views::{CommittedMessage, CompactionOrigin, CompactionView, MessageContent},
};

use super::cards::{Env, running_mark, status_mark};
use super::{ViewAnchor, content_text_when};
use crate::core_client::live_compaction::{LiveCompaction, Phase};
use crate::core_client::tool_activity::format_time;
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::{copy_id_button, soft_frame};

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

fn title(ui: &mut Ui, glyph: &str, text: &str, color: egui::Color32) {
    let label = ui.add(
        Label::new(RichText::new(icons::with_icon(glyph, text)).color(color)).selectable(false),
    );
    label.widget_info(|| WidgetInfo::labeled(WidgetType::Label, true, text));
}

/// The committed row of a successful compaction, as a card.
pub(super) fn card(ui: &mut Ui, env: &mut Env<'_, '_>, message: &CommittedMessage) {
    let Some(view) = &message.compaction else {
        return;
    };
    let idle = matches!(view.origin, CompactionOrigin::Idle { .. });
    // Keyed by the row: this card is the one the live card of the operation handed over to.
    let id = egui::Id::new(("compaction-open", message.run.as_str(), message.index.get()));
    ui.push_id(id, |ui| {
        let open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
        soft_frame(palette().SURFACE).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let head = ui.horizontal_wrapped(|ui| {
                let glyph = if idle {
                    icons::MOON
                } else {
                    icons::ARROWS_IN_LINE_VERTICAL
                };
                title(ui, glyph, "Context compacted", palette().TEXT);
                ui.add(Label::new(muted(facts(view))).selectable(false));
            });
            if idle {
                head.response.on_hover_text(IDLE_HINT);
            }
            let caret = if open {
                icons::CARET_DOWN
            } else {
                icons::CARET_RIGHT
            };
            let toggle = ui.add(
                Label::new(muted(format!("{caret} Details")))
                    .selectable(false)
                    .sense(Sense::click()),
            );
            toggle.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, "Details"));
            if toggle.clicked() {
                ui.data_mut(|data| data.insert_temp(id, !open));
            }
            if open {
                details(ui, env, message, view);
            }
        });
    });
}

/// The part a person opens: the facts of the replacement, and the summary. Its text is read
/// only when this is drawn.
fn details(ui: &mut Ui, env: &mut Env<'_, '_>, message: &CommittedMessage, view: &CompactionView) {
    ui.add_space(SP_1);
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
    let Some(text) = content_text_when(
        ui,
        env.requested_bodies,
        env.cache,
        &message.content,
        env.effects,
        false,
    ) else {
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
            ui.add(Label::new(text).wrap());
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
            soft_frame(palette().SURFACE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let head = ui.horizontal(|ui| {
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
                    title(ui, icons::ARROWS_IN_LINE_VERTICAL, name, color);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        match card.phase {
                            Phase::Running { .. } => running_mark(ui),
                            Phase::Completed => {}
                            Phase::DidNotComplete => {
                                status_mark(
                                    ui,
                                    icons::WARNING,
                                    palette().WARNING_FG,
                                    "Not completed",
                                );
                            }
                        }
                        if let Some(time) = card.time(now) {
                            let time =
                                ui.add(Label::new(muted(format_time(time))).selectable(false));
                            if card.from_snapshot {
                                time.on_hover_text("Time observed by this window");
                            }
                        }
                    });
                });
                in_view = ui.is_rect_visible(head.response.rect);
                if let Phase::Running {
                    preview,
                    preview_truncated,
                    ..
                } = &card.phase
                    && !preview.is_empty()
                {
                    ui.add_space(SP_1);
                    let shown = if *preview_truncated {
                        format!("\u{2026}{preview}")
                    } else {
                        preview.clone()
                    };
                    egui::ScrollArea::vertical()
                        .id_salt("compaction-preview")
                        .max_height(TEXT_MAX_HEIGHT)
                        .stick_to_bottom(true)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.add(Label::new(muted(shown)).wrap());
                        });
                }
            });
        },
    );
    card.running() && in_view
}
