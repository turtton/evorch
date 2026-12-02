//! The divider a successful manual or idle compaction leaves in the conversation: a line with
//! `Context compacted` in the middle. An idle one differs by the moon and by the minutes of
//! the delay it fired with, which is the configured delay and not a time measured.

use egui::{FontId, Sense, Stroke, Ui, vec2};
use workbench_protocol::views::{CommittedMessage, CompactionOrigin, CompactionView};

use crate::theme::{icons, tokens::*};

/// Tokens as the divider names them: `182K`, `1.2M`, `840`.
fn tokens(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..1_000_000 => format!("{}K", (count + 500) / 1_000),
        _ => format!("{:.1}M", count as f64 / 1_000_000.0),
    }
}

/// What the divider says.
pub(super) fn label(view: &CompactionView) -> String {
    let when = match view.origin {
        CompactionOrigin::Manual => String::new(),
        CompactionOrigin::Idle { delay_minutes } => format!(" while idle ({delay_minutes} min)"),
    };
    format!(
        "Context compacted{when} \u{b7} {} \u{2192} {} tokens",
        tokens(view.tokens_before),
        tokens(view.tokens_after)
    )
}

/// The hover text of an idle divider. It says when the compaction is planned from, which is
/// the last request, and that it waits for an idle conversation.
pub(super) const IDLE_HINT: &str = "Compacted while the conversation waited for input, before its prompt cache expired. The delay is counted from the last request.";

pub(super) fn divider(ui: &mut Ui, message: &CommittedMessage) {
    let Some(view) = &message.compaction else {
        return;
    };
    let idle = matches!(view.origin, CompactionOrigin::Idle { .. });
    let text = label(view);
    let named = text.clone();
    let color = palette().TEXT_MUTED;
    let font = FontId::proportional(FONT_SMALL);
    let glyph = if idle {
        icons::MOON
    } else {
        icons::ARROWS_IN_LINE_VERTICAL
    };
    let galley = ui.painter().layout_no_wrap(text, font.clone(), color);
    let icon = ui.painter().layout_no_wrap(glyph.to_owned(), font, color);
    let icon_width = icon.size().x + SP_1;
    let height = galley.size().y.max(ROW_DENSE * 0.75) + SP_2;
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, named.as_str()));
    let middle = rect.center();
    let content = galley.size().x + icon_width;
    let gap = SP_2;
    let left = middle.x - content / 2.0 - gap;
    let right = middle.x + content / 2.0 + gap;
    let line = Stroke::new(1.0, palette().BORDER);
    let painter = ui.painter();
    if left > rect.min.x {
        painter.hline(rect.min.x..=left, middle.y, line);
    }
    if right < rect.max.x {
        painter.hline(right..=rect.max.x, middle.y, line);
    }
    let mut x = middle.x - content / 2.0;
    let width = icon.size().x;
    painter.galley(egui::pos2(x, middle.y - icon.size().y / 2.0), icon, color);
    x += width + SP_1;
    painter.galley(
        egui::pos2(x, middle.y - galley.size().y / 2.0),
        galley,
        color,
    );
    if idle {
        response.on_hover_text(IDLE_HINT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(origin: CompactionOrigin) -> CompactionView {
        CompactionView {
            origin,
            tokens_before: 182_000,
            tokens_after: 24_000,
        }
    }

    // Given: a manual and an idle compaction of the same sizes
    // When: the divider is labelled
    // Then: only the idle one names the configured minutes
    #[test]
    fn only_an_idle_divider_names_the_delay() {
        assert_eq!(
            label(&view(CompactionOrigin::Manual)),
            "Context compacted \u{b7} 182K \u{2192} 24K tokens"
        );
        assert_eq!(
            label(&view(CompactionOrigin::Idle { delay_minutes: 55 })),
            "Context compacted while idle (55 min) \u{b7} 182K \u{2192} 24K tokens"
        );
    }

    // Given: the hover text of an idle divider
    // When: it is read
    // Then: it counts from the last request and never from the start of the wait
    #[test]
    fn the_hint_counts_from_the_last_request() {
        assert!(IDLE_HINT.contains("last request"));
        assert!(!IDLE_HINT.contains("waiting"));
    }
}

#[cfg(test)]
mod draw_tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};
    use workbench_protocol::{
        ids::{RunId, ThreadId},
        views::{MessageContent, MessageRole},
        wire::Sequence,
    };

    fn row(index: u64, origin: CompactionOrigin) -> CommittedMessage {
        CommittedMessage {
            thread: ThreadId::new("t").unwrap(),
            run: RunId::new("r").unwrap(),
            index: Sequence(index),
            role: MessageRole::Compaction,
            content: MessageContent::Inline {
                text: String::new(),
            },
            tool: None,
            context_len: None,
            compaction: Some(CompactionView {
                origin,
                tokens_before: 182_000,
                tokens_after: 24_000,
            }),
            presentation: None,
        }
    }

    // Given: a manual and an idle divider
    // When: they are drawn
    // Then: each shows its sentence once, and a row without the data draws nothing
    #[test]
    fn both_dividers_are_drawn_and_a_row_without_data_is_not() {
        let manual = row(1, CompactionOrigin::Manual);
        let idle = row(2, CompactionOrigin::Idle { delay_minutes: 55 });
        let bare = CommittedMessage {
            compaction: None,
            ..row(3, CompactionOrigin::Manual)
        };
        let mut harness = Harness::builder()
            .with_size(egui::vec2(640.0, 160.0))
            .build_ui(|ui| {
                crate::theme::style::install_preset(
                    ui.ctx(),
                    crate::theme::style::ThemePreset::Graphite,
                );
                ui.label("Updated the README section.");
                divider(ui, &manual);
                ui.label("Thanks. Next, the changelog.");
                divider(ui, &idle);
                divider(ui, &bare);
            });
        harness.run_steps(3);
        harness.get_by_label("Context compacted \u{b7} 182K \u{2192} 24K tokens");
        harness
            .get_by_label("Context compacted while idle (55 min) \u{b7} 182K \u{2192} 24K tokens");
        if let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") {
            let path = std::path::PathBuf::from(path);
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            harness
                .render()
                .unwrap()
                .save(path.with_file_name(format!("{stem}-dividers.png")))
                .unwrap();
        }
    }
}
