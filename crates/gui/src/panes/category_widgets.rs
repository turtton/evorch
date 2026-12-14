//! The heading of a project category in the sidebar and its empty row, drawn from plain values.
//! The caller owns what a click, a drag or a menu on them does.
use egui::{Align2, Color32, FontId, Rect, Response, Role, Sense, Stroke, Ui, WidgetInfo, vec2};

use super::phase_glyph::{Glyph, glyph};
use super::sidebar_widgets::{Attention, running_spinner};
use crate::theme::icons;
use crate::theme::tokens::{FONT_SMALL, R_SM, SP_1, SP_2, palette};

/// Height of a heading's bar.
pub const HEADER_HEIGHT: f32 = 24.0;
/// The space above a heading that follows other rows.
pub const HEADER_GAP: f32 = 10.0;
/// The space above the first heading when no project comes before it: the place a project is
/// dropped to be uncategorized. Tall enough for the label that marks it.
pub const UNCATEGORIZED_ZONE: f32 = 22.0;

/// What a heading shows.
#[derive(Clone, Copy, Debug)]
pub struct HeaderView<'a> {
    pub name: &'a str,
    pub open: bool,
    /// The projects in the category that are shown; the count is only drawn while it is folded.
    pub count: usize,
    /// What a folded category hides: a run that works, and what asks for the person.
    pub running: bool,
    pub attention: Attention,
    /// Outline it as the place a dragged project would go into.
    pub highlight: bool,
    /// The space left above the heading: a gap where other rows come before it, the place of the
    /// Uncategorized where there are none.
    pub lead: f32,
}

/// A heading as it was laid out.
pub struct Header {
    /// Click to fold or unfold; drag to move the category.
    pub response: Response,
    /// The bar, without the gap above.
    pub bar: Rect,
    /// The top of the gap, where the category's block begins.
    pub top: f32,
}

/// Draws a category's heading across the width of `ui`.
pub fn category_header(ui: &mut Ui, view: HeaderView<'_>) -> Header {
    let top = ui.cursor().top();
    if view.lead > 0.0 {
        ui.add_space(view.lead);
    }
    let (bar, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), HEADER_HEIGHT),
        Sense::click_and_drag(),
    );
    let label = format!("Category {}", view.name);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), &label));
    if ui.is_rect_visible(bar) {
        paint_header(ui, bar, &response, view);
    }
    Header { response, bar, top }
}

fn paint_header(ui: &mut Ui, bar: Rect, response: &Response, view: HeaderView<'_>) {
    let p = palette();
    let color = if response.hovered() || view.highlight {
        p.TEXT
    } else {
        p.TEXT_MUTED
    };
    if view.highlight {
        ui.painter().rect_stroke(
            bar,
            egui::CornerRadius::same(R_SM),
            Stroke::new(1.5, p.ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    let caret = if view.open {
        icons::CARET_DOWN
    } else {
        icons::CARET_RIGHT
    };
    let font = FontId::proportional(FONT_SMALL);
    ui.painter().text(
        bar.left_center() + vec2(SP_2 + 6.0, 0.0),
        Align2::CENTER_CENTER,
        caret,
        font.clone(),
        color,
    );
    let right = if view.open {
        bar.right() - SP_2
    } else {
        let mut strip = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(bar.shrink2(vec2(SP_2, 0.0)))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        strip.spacing_mut().item_spacing.x = SP_1;
        count_pill(&mut strip, view.count);
        if view.attention.question || view.attention.approval {
            let label = "A thread in this category needs an answer";
            glyph(&mut strip, Glyph::Bubble, p.WARNING_FG)
                .widget_info(|| WidgetInfo::labeled(Role::Label, true, label));
        } else if view.attention.unread {
            let (rect, _) = strip.allocate_exact_size(vec2(FONT_SMALL, FONT_SMALL), Sense::hover());
            strip
                .painter()
                .circle_filled(rect.center(), SP_1 + 1.0, p.ACCENT);
        }
        if view.running {
            running_spinner(&mut strip, "A thread in this category is running", p.ACCENT);
        }
        strip.min_rect().left() - SP_2
    };
    let text_left = bar.left() + SP_2 + 18.0;
    let width = (right - text_left).max(0.0);
    let galley = ui
        .painter()
        .layout(view.name.to_uppercase(), font, color, width);
    let mut job = egui::text::LayoutJob::simple_singleline(
        view.name.to_uppercase(),
        FontId::proportional(FONT_SMALL),
        color,
    );
    job.wrap.max_width = width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    let galley = if galley.size().x > width {
        ui.painter().layout_job(job)
    } else {
        galley
    };
    ui.painter().galley(
        egui::pos2(text_left, bar.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
}

fn count_pill(ui: &mut Ui, count: usize) {
    if count == 0 {
        return;
    }
    let galley = ui.painter().layout_no_wrap(
        count.to_string(),
        FontId::proportional(FONT_SMALL),
        palette().TEXT_MUTED,
    );
    let size = vec2(
        (galley.size().x + SP_2).max(galley.size().y + SP_1),
        galley.size().y + SP_1,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same((size.y / 2.0) as u8),
        Stroke::new(1.0, palette().BORDER),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        rect.center() - galley.size() / 2.0,
        galley,
        palette().TEXT_MUTED,
    );
    let label = format!("{count} projects");
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, &label));
    response.on_hover_text(label);
}

/// The row of an open category with no project in it. Returns its rectangle.
pub fn empty_category_row(ui: &mut Ui, highlight: bool) -> Rect {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), crate::theme::tokens::ROW_DENSE),
        Sense::hover(),
    );
    let label = "No projects \u{b7} drag one here";
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, label));
    let p = palette();
    let color = if highlight { p.ACCENT } else { p.BORDER };
    let frame = rect.shrink2(vec2(SP_2, 2.0));
    let corners = [
        frame.left_top(),
        frame.right_top(),
        frame.right_bottom(),
        frame.left_bottom(),
        frame.left_top(),
    ];
    ui.painter().extend(egui::Shape::dashed_line(
        &corners,
        Stroke::new(1.0, color),
        4.0,
        3.0,
    ));
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(FONT_SMALL),
        if highlight { p.TEXT } else { p.TEXT_MUTED },
    );
    rect
}

/// The thin line of a project's insertion point: a ring at the left end, `label` over the right
/// end when given.
pub fn paint_project_line(painter: &egui::Painter, y: f32, x0: f32, x1: f32, label: Option<&str>) {
    let color = palette().ACCENT;
    painter.line_segment(
        [egui::pos2(x0 + 4.0, y), egui::pos2(x1, y)],
        Stroke::new(2.0, color),
    );
    painter.circle_stroke(egui::pos2(x0 + 3.0, y), 3.0, Stroke::new(2.0, color));
    if let Some(label) = label {
        let galley = painter.layout_no_wrap(
            label.to_owned(),
            FontId::proportional(FONT_SMALL),
            Color32::WHITE,
        );
        let pill = Rect::from_min_size(
            egui::pos2(x1 - galley.size().x - SP_2 * 2.0, y - galley.size().y - 4.0),
            galley.size() + vec2(SP_2 * 2.0, 4.0),
        );
        painter.rect_filled(pill, egui::CornerRadius::same(8), color);
        painter.galley(pill.min + vec2(SP_2, 2.0), galley, Color32::WHITE);
    }
}

/// The thick line between categories.
pub fn paint_category_line(painter: &egui::Painter, y: f32, x0: f32, x1: f32) {
    painter.line_segment(
        [egui::pos2(x0, y), egui::pos2(x1, y)],
        Stroke::new(3.0, palette().ACCENT),
    );
}
