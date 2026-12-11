//! Transcript pieces drawn from plain text, shared by the embedded workbench and the
//! core client: neither the event bus nor the core's protocol reaches them.
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, RichText, Ui};

use crate::theme::icons::{self};
use crate::theme::tokens::*;
use crate::theme::widgets::soft_frame;

/// The text is offered to `marks` as one piece, to be drawn with a background where it
/// names (search hits).
pub fn user_bubble(
    ui: &mut egui::Ui,
    text: &str,
    skills: &[String],
    marks: Option<&egui_commonmark::TextMarksFn<'_>>,
) {
    let marks = marks
        .map(|marks| marks(egui_commonmark::TextPiece::Text(text)))
        .unwrap_or_default();
    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
        let max_width = (ui.available_width() * 0.8).max(120.0);
        soft_frame(palette().SURFACE_RAISED)
            .corner_radius(egui::CornerRadius::same(R_XL))
            .show(ui, |ui| {
                ui.set_max_width(max_width);
                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                    let response = marked_label(ui, text, &marks);
                    let label = format!("You: {text}");
                    response
                        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &label));
                    if !skills.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            for skill in skills {
                                ui.label(
                                    egui::RichText::new(icons::with_icon(
                                        icons::SPARKLE,
                                        format!("skill: {skill}"),
                                    ))
                                    .small()
                                    .color(palette().TEXT_MUTED),
                                )
                                .on_hover_text("Skill body attached when sent");
                            }
                        });
                    }
                });
            });
    });
}

/// `text` as a wrapped label in the body style, with the background of each of `marks` (byte
/// ranges of `text`). The mark that asks for it is scrolled into view itself, at its place in
/// the wrapped text, not the label, which may be taller than the view.
pub fn marked_label(
    ui: &mut Ui,
    text: &str,
    marks: &[egui_commonmark::TextMark],
) -> egui::Response {
    if marks.is_empty() {
        return ui.add(egui::Label::new(egui::RichText::new(text).color(palette().TEXT)).wrap());
    }
    let wrap_width = ui.available_width();
    let job = marked_job(ui, text, marks);
    let response = ui.add(egui::Label::new(job.clone()).wrap());
    if let Some(mark) = marks.iter().find(|mark| mark.reveal) {
        let mut laid_out = job;
        laid_out.wrap.max_width = wrap_width;
        let galley = ui.fonts_mut(|fonts| fonts.layout_job(laid_out));
        let chars = text[..mark.range.start.min(text.len())].chars().count();
        let place = galley
            .pos_from_cursor(egui::text::CCursor::new(chars))
            .translate(response.rect.min.to_vec2());
        ui.scroll_to_rect(place, Some(egui::Align::Center));
    }
    response
}

/// `text` as a layout job in the bubble's text style, with the background of each mark.
fn marked_job(ui: &egui::Ui, text: &str, marks: &[egui_commonmark::TextMark]) -> LayoutJob {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let format = |background: Color32| TextFormat {
        font_id: font.clone(),
        color: palette().TEXT,
        background,
        ..TextFormat::default()
    };
    let mut ordered: Vec<_> = marks.iter().collect();
    ordered.sort_by_key(|mark| mark.range.start);
    let mut job = LayoutJob::default();
    let mut at = 0;
    for mark in ordered {
        let end = mark.range.end.min(text.len());
        if mark.range.start < at
            || mark.range.start >= end
            || !text.is_char_boundary(mark.range.start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        job.append(
            &text[at..mark.range.start],
            0.0,
            format(Color32::TRANSPARENT),
        );
        job.append(&text[mark.range.start..end], 0.0, format(mark.fill));
        at = end;
    }
    job.append(&text[at..], 0.0, format(Color32::TRANSPARENT));
    job
}

pub fn event_line(ui: &mut egui::Ui, icon: &str, text: &str, color: Color32, hover: Option<&str>) {
    ui.horizontal_wrapped(|ui| {
        ui.add_space(SP_1);
        ui.spacing_mut().item_spacing.x = SP_2;
        ui.label(
            egui::RichText::new(icon)
                .size(FONT_SMALL + 1.0)
                .color(color),
        );
        let response = ui.add(
            egui::Label::new(
                egui::RichText::new(text)
                    .size(FONT_SMALL)
                    .color(palette().TEXT_MUTED),
            )
            .wrap(),
        );
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
        if let Some(hover) = hover {
            response.on_hover_text(hover);
        }
    });
}

pub fn request_card(ui: &mut Ui, title: &str, radius: u8, body: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(palette().SURFACE)
        .stroke(egui::Stroke::new(STATUS_STROKE, attention_color()))
        .corner_radius(radius)
        .inner_margin(SP_2)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(title).strong().color(attention_color())).wrap());
            ui.add_space(SP_2);
            body(ui);
        });
    ui.add_space(SP_2);
}

pub fn full_input(ui: &mut Ui, text: &str) {
    egui::Frame::new()
        .fill(palette().CANVAS)
        .inner_margin(SP_2)
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).monospace().size(FONT_MONO))
                    .wrap()
                    .selectable(true),
            );
        });
    ui.add_space(SP_2);
}

pub fn code_block(ui: &mut Ui, content: &str, color: Color32) {
    egui::Frame::new()
        .fill(palette().SURFACE_RAISED)
        .corner_radius(R_SM)
        .inner_margin(SP_2)
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(content).monospace().color(color)).wrap());
        });
}

pub fn diff_block(ui: &mut Ui, content: &str) {
    let mut job = LayoutJob::default();
    for line in content.split_inclusive('\n') {
        let color = if line.starts_with('+') && !line.starts_with("+++ ") {
            palette().SUCCESS
        } else if line.starts_with('-') && !line.starts_with("--- ") {
            palette().ERROR_FG
        } else if line.starts_with("@@") {
            palette().INFO
        } else {
            palette().TEXT
        };
        job.append(
            line,
            0.0,
            TextFormat {
                font_id: FontId::monospace(FONT_SMALL),
                color,
                ..Default::default()
            },
        );
    }
    egui::Frame::new()
        .fill(palette().SURFACE_RAISED)
        .corner_radius(R_SM)
        .inner_margin(SP_2)
        .show(ui, |ui| {
            egui::ScrollArea::horizontal().show(ui, |ui| {
                ui.add(egui::Label::new(job).wrap_mode(egui::TextWrapMode::Extend));
            });
        });
}

/// Tracks IME preedit across frames so Enter can confirm a conversion without sending.
pub fn ime_composing(ui: &egui::Ui, id: egui::Id) -> bool {
    let mut composing = ui.data(|data| data.get_temp::<bool>(id).unwrap_or_default());
    ui.input(|input| {
        for event in &input.events {
            if let egui::Event::Ime(event) = event {
                #[allow(deprecated)] // Accept legacy backend Enabled/Disabled events too.
                match event {
                    egui::ImeEvent::Preedit { text, .. } => composing = !text.is_empty(),
                    egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled => composing = false,
                    egui::ImeEvent::Enabled | egui::ImeEvent::DeleteSurrounding { .. } => {}
                }
            }
        }
    });
    composing
}

/// The heading with `status` on its row and, under it in small type, the model and
/// provider of the run when known.
pub fn run_transcript_header(
    ui: &mut Ui,
    run_id: &str,
    agent_name: Option<&str>,
    model: Option<&str>,
    status: impl FnOnce(&mut Ui),
) {
    ui.horizontal(|ui| {
        ui.label(crate::theme::text::h3(match agent_name {
            Some(name) => format!("Transcript: {name}"),
            None => "Transcript".to_owned(),
        }));
        crate::theme::widgets::copy_id_button(ui, "Copy run ID", run_id);
        status(ui);
    });
    if let Some(model) = model {
        ui.label(crate::theme::text::muted(model_line(model)));
    }
}

/// `profile/model` as "model · provider"; a model without a profile is shown as it is.
/// The profile is the part before the first slash, as a model id may hold slashes.
pub fn model_line(model: &str) -> String {
    match model.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            format!("{model} · {provider}")
        }
        _ => model.to_owned(),
    }
}

pub fn run_transcript_empty(ui: &mut Ui, agent_name: Option<&str>) {
    crate::theme::widgets::empty_state(
        ui,
        &match agent_name {
            Some(name) => format!("No events for {name} yet"),
            None => "No events yet".to_owned(),
        },
        "Messages and tool activity will appear as this agent runs.",
        None,
    );
}

/// Stop halts only the current run; once it is stopped with subagents still
/// running, the same button becomes Stop subagents and halts the whole subtree.
pub fn stop_button(ui: &mut Ui, stopped: bool, running_children: usize) -> egui::Response {
    let (label, color, fill, hover) = if stopped {
        (
            "Stop subagents",
            palette().WARNING_FG,
            palette().SURFACE_RAISED,
            format!(
                "Stop {} (Esc)",
                if running_children == 1 {
                    "the running subagent".to_owned()
                } else {
                    format!("all {running_children} running subagents")
                }
            ),
        )
    } else {
        (
            "Stop",
            palette().ERROR_FG,
            palette().ERROR_SURFACE,
            "Stop the run (Esc). Its subagents keep running until stopped separately.".to_owned(),
        )
    };
    ui.add(egui::Button::new(RichText::new(label).color(color)).fill(fill))
        .on_hover_text(hover)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable as _;

    // Given: models with and without a provider profile
    // When: they are shown / Then: the model leads and the profile follows, or the model alone
    #[test]
    fn model_line_names_model_then_provider() {
        assert_eq!(model_line("work/gpt-5"), "gpt-5 · work");
        assert_eq!(model_line("or/anthropic/claude"), "anthropic/claude · or");
        assert_eq!(model_line("fixed-model"), "fixed-model");
        assert_eq!(model_line("/x"), "/x");
    }

    // Given: a run header with a status and a model
    // When: it is drawn / Then: the status shares the title's row and the model is a line below
    #[test]
    fn the_status_shares_the_title_row_and_the_model_follows_below() {
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .build_ui(|ui| {
                crate::theme::install(ui.ctx());
                run_transcript_header(ui, "run-a", Some("tester"), Some("work/gpt-5"), |ui| {
                    ui.label("status");
                });
            });
        harness.run();
        let title = harness.get_by_label("Transcript: tester").rect();
        let status = harness.get_by_label("status").rect();
        let model = harness.get_by_label("gpt-5 · work").rect();
        assert!(
            (title.center().y - status.center().y).abs() < title.height(),
            "status on the title row: {title:?} {status:?}"
        );
        assert!(model.top() >= title.bottom() - 1.0, "model below the title");
    }

    // Given: a run that works, and a stopped one with one and with three subagents left
    // When: the stop button is hovered
    // Then: the first says what Stop stops and what it leaves; the others name the subagents
    // they stop, in the singular or the plural
    #[test]
    fn stop_tooltips_name_what_each_press_stops() {
        for (stopped, children, button, hover) in [
            (
                false,
                0,
                "Stop",
                "Stop the run (Esc). Its subagents keep running until stopped separately.",
            ),
            (true, 1, "Stop subagents", "Stop the running subagent (Esc)"),
            (
                true,
                3,
                "Stop subagents",
                "Stop all 3 running subagents (Esc)",
            ),
        ] {
            let mut harness = egui_kittest::Harness::builder()
                .allow_missing_glyphs()
                .build_ui(move |ui| {
                    crate::theme::install(ui.ctx());
                    stop_button(ui, stopped, children);
                });
            harness.run();
            harness.get_by_label(button).hover();
            harness.run_steps(6);
            harness.get_by_label(hover);
        }
    }
}
