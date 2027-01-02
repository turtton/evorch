use egui::{
    Align, Button, Color32, CornerRadius, Frame, Id, Layout, Margin, Rect, Response, RichText,
    Role, Sense, Stroke, Ui, UiBuilder, WidgetInfo,
};

use super::icons;
use super::text::{h3, medium, muted};
use super::tokens::*;

pub fn pane_root<R>(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    let out = ui.scope_builder(
        UiBuilder::new()
            .id_salt(("pane-root", title))
            .sense(Sense::hover()),
        add,
    );
    out.response
        .widget_info(|| WidgetInfo::labeled(Role::Pane, true, title));
    out.inner
}

pub fn surface_frame(fill: Color32) -> Frame {
    Frame::new()
        .fill(fill)
        .inner_margin(Margin::same(SP_3 as i8))
        .corner_radius(CornerRadius::same(R_MD))
        .stroke(Stroke::new(1.0, palette().BORDER))
}

/// What a standard `egui::Modal` draws: a screen-wide `OVERLAY` backdrop and a
/// `surface_frame(SURFACE_RAISED)` panel. Panics naming the missing part.
#[cfg(test)]
pub(crate) fn assert_standard_modal(output: &egui::FullOutput, screen: Rect) {
    fn rects<'a>(shape: &'a egui::Shape, out: &mut Vec<&'a egui::epaint::RectShape>) {
        match shape {
            egui::Shape::Rect(rect) => out.push(rect),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| rects(shape, out)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    for clipped in &output.shapes {
        rects(&clipped.shape, &mut found);
    }
    let palette = palette();
    assert!(
        found
            .iter()
            .any(|r| r.rect == screen && r.fill == palette.OVERLAY),
        "no screen-wide OVERLAY backdrop; screen-wide fills: {:?}",
        found
            .iter()
            .filter(|r| r.rect == screen)
            .map(|r| r.fill)
            .collect::<Vec<_>>()
    );
    assert!(
        found.iter().any(|r| r.rect != screen
            && r.fill == palette.SURFACE_RAISED
            && r.stroke == Stroke::new(1.0, palette.BORDER)
            && r.corner_radius == CornerRadius::same(R_MD)),
        "no surface_frame(SURFACE_RAISED) panel"
    );
}

/// Borderless rounded surface: elevation comes from fill alone.
pub fn soft_frame(fill: Color32) -> Frame {
    Frame::new()
        .fill(fill)
        .inner_margin(Margin::symmetric(SP_3 as i8, SP_2 as i8))
        .corner_radius(CornerRadius::same(R_LG))
}

/// Fill for an interactive row, fading the hover highlight in and out.
pub fn row_fill(ui: &Ui, id: Id, hovered: bool, selected: bool) -> Color32 {
    let t = ui
        .ctx()
        .animate_bool_with_time(id.with("row-hover"), hovered || selected, HOVER_FADE);
    let target = if selected {
        palette().ACTIVE_ROW
    } else {
        palette().HOVER_ROW
    };
    Color32::TRANSPARENT.lerp_to_gamma(target, t)
}

/// A card of the transcript that sits on `SURFACE` with the compact padding of a row: 6 above, 8
/// at the sides and `bottom` below (artifacts, the details block of a compaction).
pub fn block_frame(bottom: i8) -> Frame {
    Frame::new()
        .fill(palette().SURFACE)
        .inner_margin(Margin {
            left: SP_2 as i8,
            right: SP_2 as i8,
            top: 6,
            bottom,
        })
        .corner_radius(CornerRadius::same(R_SM))
}

/// The row of a tool call: no background at rest, the hover fill of a row while the pointer is
/// on it, and, opened, a `SURFACE` card that shows its `BORDER` outline while the pointer is on
/// it. Padding is 2 above and below and 8 at the sides, 8 below when opened. The outline is
/// always laid out (transparent at rest) so that hovering moves nothing.
pub fn compact_card<R>(
    ui: &mut Ui,
    id: Id,
    expanded: bool,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let outline = if expanded { STATUS_STROKE } else { 0.0 };
    let line = outline as i8;
    let side = SP_2 as i8;
    let bottom = if expanded { side } else { 2 };
    let frame = Frame::new()
        .inner_margin(Margin {
            left: side - line,
            right: side - line,
            top: 2 - line,
            bottom: bottom - line,
        })
        .stroke(Stroke::new(outline, Color32::TRANSPARENT))
        .corner_radius(CornerRadius::same(R_SM));
    let mut prepared = frame.begin(ui);
    prepared
        .content_ui
        .set_width(prepared.content_ui.available_width());
    let inner = add_contents(&mut prepared.content_ui);
    let outer = prepared.frame.widget_rect(prepared.content_ui.min_rect());
    let hovered = ui.rect_contains_pointer(outer);
    if expanded {
        let t = ui
            .ctx()
            .animate_bool_with_time(id.with("card-hover"), hovered, HOVER_FADE);
        prepared.frame = prepared.frame.fill(palette().SURFACE).stroke(Stroke::new(
            outline,
            Color32::TRANSPARENT.lerp_to_gamma(palette().BORDER, t),
        ));
    } else {
        prepared.frame = prepared.frame.fill(row_fill(ui, id, hovered, false));
    }
    prepared.end(ui);
    inner
}

/// Makes the controls drawn by `add_contents` compact: [`CONTROL_COMPACT`] high, with
/// `padding_x` at the sides and their text `font_size` points.
pub fn compact_controls<R>(
    ui: &mut Ui,
    (padding_x, font_size): (f32, f32),
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let saved = ui.style().clone();
    {
        let style = ui.style_mut();
        style.spacing.button_padding = egui::vec2(padding_x, 0.0);
        style.spacing.interact_size = egui::vec2(CONTROL_COMPACT, CONTROL_COMPACT);
        for text_style in [egui::TextStyle::Button, egui::TextStyle::Body] {
            if let Some(font) = style.text_styles.get_mut(&text_style) {
                font.size = font_size;
            }
        }
    }
    let out = add_contents(ui);
    ui.set_style(saved);
    out
}

/// egui's radio button with a border that shows against the ground and its own fill, as the theme
/// gives checkboxes. egui has no style for radio buttons alone, so the border is set around the one
/// drawn here. A pressed or focused radio button keeps its accent border.
pub fn radio<'a>(selected: bool, atoms: impl egui::IntoAtoms<'a>) -> impl egui::Widget {
    move |ui: &mut Ui| {
        let saved = ui.style().clone();
        let visuals = ui.visuals_mut();
        let border = visuals.weak_text_color();
        visuals.widgets.inactive.bg_stroke.color = border;
        visuals.widgets.hovered.bg_stroke.color = border;
        visuals.widgets.noninteractive.bg_stroke.color = border;
        let response = ui.add(egui::RadioButton::new(selected, atoms));
        ui.set_style(saved);
        response
    }
}

/// [`egui::Ui::radio_value`] with [`radio`].
pub fn radio_value<'a, Value: PartialEq>(
    ui: &mut Ui,
    current: &mut Value,
    alternative: Value,
    atoms: impl egui::IntoAtoms<'a>,
) -> Response {
    let mut response = ui.add(radio(*current == alternative, atoms));
    if response.clicked() && *current != alternative {
        *current = alternative;
        response.mark_changed();
    }
    response
}

/// Buttons drawn in `ui` have no frame at rest, and show `HOVER_ROW` with a `BORDER` outline
/// while hovered.
pub fn ghost_hover(ui: &mut Ui) {
    let p = palette();
    let widgets = &mut ui.style_mut().visuals.widgets;
    for idle in [&mut widgets.inactive, &mut widgets.noninteractive] {
        idle.weak_bg_fill = Color32::TRANSPARENT;
        idle.bg_stroke = Stroke::NONE;
    }
    widgets.hovered.weak_bg_fill = p.HOVER_ROW;
    widgets.hovered.bg_stroke = Stroke::new(STATUS_STROKE, p.BORDER);
}

/// Hover highlights of the widgets drawn in `ui` in the overlay colour, without an outline: on
/// `SURFACE_RAISED` the hover colour of a row is too close to the ground to be seen.
pub fn overlay_hover(ui: &mut Ui) {
    let overlay = palette().OVERLAY;
    let widgets = &mut ui.style_mut().visuals.widgets;
    for state in [&mut widgets.hovered, &mut widgets.active] {
        state.weak_bg_fill = overlay;
        state.bg_stroke = Stroke::NONE;
    }
}

pub fn status_dot(ui: &mut Ui, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(DOT_SIZE, DOT_SIZE), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), DOT_SIZE / 2.0, color);
    response
}

/// Status dot with a soft halo while `active` (e.g. running). The halo is
/// static: a breathing animation would repaint continuously while any run is
/// live, and running rows already carry a spinner.
pub fn halo_dot(ui: &mut Ui, color: Color32, active: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(DOT_SIZE, DOT_SIZE), Sense::hover());
    let painter = ui.painter();
    if active {
        painter.circle_filled(
            rect.center(),
            DOT_SIZE / 2.0 + 3.0,
            color.gamma_multiply(0.2),
        );
    }
    painter.circle_filled(rect.center(), DOT_SIZE / 2.0, color);
    response
}

/// A failure reason in `color`: runtime reasons can be Japanese, so the label
/// shows the English form and the original text is kept in the hover.
pub fn reason_label(ui: &mut Ui, color: Color32, raw: impl AsRef<str>) -> Response {
    reason_label_with(ui, color, raw, str::to_owned)
}

/// [`reason_label`] with the English reason embedded in a longer `text`.
pub fn reason_label_with(
    ui: &mut Ui,
    color: Color32,
    raw: impl AsRef<str>,
    text: impl FnOnce(&str) -> String,
) -> Response {
    let raw = raw.as_ref();
    let shown = crate::model::failure_text::english(raw);
    let response = ui.colored_label(color, text(&shown));
    if shown == raw {
        response
    } else {
        response.on_hover_text(raw)
    }
}

pub fn badge(ui: &mut Ui, text: impl Into<String>, fg: Color32, bg: Color32) -> Response {
    Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(R_PILL))
        .inner_margin(Margin::symmetric(SP_1 as i8 + 2, 0))
        .show(ui, |ui| ui.label(medium(text).size(FONT_BADGE).color(fg)))
        .response
}

/// The frame of a state badge: an outline in `accent`, filled with it when `filled`.
/// Only the frame is shared; when to fill, and the label, glyph and hover inside, stay with
/// the caller. (A fact label such as [`badge`] is a filled pill instead.)
pub fn state_badge_frame(accent: Color32, filled: bool) -> Frame {
    Frame::new()
        .fill(if filled { accent } else { Color32::TRANSPARENT })
        .stroke(Stroke::new(STATUS_STROKE, accent))
        .corner_radius(CornerRadius::same(R_SM))
        .inner_margin(Margin::symmetric(SP_1 as i8, 0))
}

/// Accent button painted as `icon text`, named `text` for accessibility.
pub fn primary_icon_button(ui: &mut Ui, icon: &str, text: &str) -> Response {
    let response = primary_button(ui, icons::with_icon(icon, text));
    accessible(&response, text);
    response
}

pub fn primary_button(ui: &mut Ui, text: impl Into<String>) -> Response {
    ui.add(
        Button::new(medium(text).color(palette().ACCENT_FG))
            .fill(palette().ACCENT)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(R_SM)),
    )
}

/// Button that only shows its frame while hovered or pressed.
pub fn ghost<'a>(text: impl Into<egui::WidgetText>) -> Button<'a> {
    Button::new(text.into())
        .frame_when_inactive(false)
        .corner_radius(CornerRadius::same(R_SM))
}

/// Icon glyph sized for toolbar and row actions.
pub fn icon_text(icon: &str) -> RichText {
    RichText::new(icon).size(FONT_ICON)
}

/// Overrides a button's accessible name, e.g. when it paints an icon.
pub fn accessible(response: &Response, label: &str) {
    let enabled = response.enabled();
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
}

/// Gives an icon-only control its accessible name and tooltip.
pub fn labeled(response: Response, label: &str) -> Response {
    accessible(&response, label);
    response.on_hover_text(label)
}

/// The side of a square icon-only control.
pub const ICON_BUTTON_SIDE: f32 = ROW_DENSE - SP_1;

/// Frameless icon button whose accessible name is `label`.
pub fn icon_button(ui: &mut Ui, icon: &str, label: &str) -> Response {
    icon_button_rich(ui, icon_text(icon), label)
}

/// Copies `value` on click; the tooltip shows the full ID and the accessible
/// name stays `label`.
pub fn copy_id_button(ui: &mut Ui, label: &str, value: &str) -> Response {
    let side = ROW_DENSE - SP_1;
    let response = ui.add(ghost(icon_text(icons::COPY)).min_size(egui::vec2(side, side)));
    accessible(&response, label);
    let response = response.on_hover_text(format!("{label}\n{value}"));
    if response.clicked() {
        ui.ctx().copy_text(value.to_owned());
    }
    response
}

pub fn icon_button_rich(ui: &mut Ui, icon: RichText, label: &str) -> Response {
    let side = ICON_BUTTON_SIDE;
    labeled(ui.add(ghost(icon).min_size(egui::vec2(side, side))), label)
}

/// Icon + text ghost button keeping `text` as its accessible name.
pub fn ghost_icon_button(ui: &mut Ui, icon: &str, text: &str) -> Response {
    let response = ui.add(ghost(RichText::new(icons::with_icon(icon, text))));
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, text));
    response
}

/// A small ⓘ that only explains, and sends nothing when clicked. `name` is its short accessible
/// name; `about` is the explanation, in three places: the description of its accessibility node
/// (set every frame, not only when it is hovered), the tooltip while the pointer is on it, and
/// the same tooltip while it has keyboard focus. Hovered and focused at once, it shows once.
pub fn info_mark(ui: &mut Ui, name: &str, about: &str) -> Response {
    let response =
        ui.add(egui::Label::new(muted(icons::INFO)).sense(Sense::focusable_noninteractive()));
    let enabled = response.enabled();
    response.widget_info(|| WidgetInfo::labeled(Role::Label, enabled, name));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_description(about);
    });
    let tooltip = if response.has_focus() {
        egui::Tooltip::for_widget(&response)
    } else {
        egui::Tooltip::for_enabled(&response)
    };
    tooltip.show(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(about));
    });
    response
}

/// One telemetry value rendered as `icon value`, keeping the full textual
/// label (`cache 99%`, `TTFT 240ms`, ...) as its accessible name.
pub fn metric(ui: &mut Ui, label: &str) -> Response {
    let (_, _, hint) = metric_parts(label);
    metric_detailed(ui, label, &format!("{hint}: {label}"), false)
}

/// [`metric`] with its own hover text, in the warning color when `warning`.
pub fn metric_detailed(ui: &mut Ui, label: &str, tooltip: &str, warning: bool) -> Response {
    let (icon, value, _) = metric_parts(label);
    let mut text = muted(icons::with_icon(icon, value));
    if warning {
        text = text.color(palette().WARNING_FG);
    }
    let response = ui.add(
        egui::Label::new(text)
            .sense(Sense::hover())
            .wrap_mode(egui::TextWrapMode::Extend),
    );
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, label));
    response.on_hover_text(tooltip)
}

fn metric_parts(label: &str) -> (&'static str, &str, &'static str) {
    let (average, rest) = match label.strip_prefix("avg ") {
        Some(rest) => (true, rest),
        None => (false, label),
    };
    let (icon, value, hint) = if let Some(value) = rest.strip_prefix('$') {
        (icons::CURRENCY_DOLLAR, value, "Cost")
    } else if let Some(value) = rest.strip_prefix("cache ") {
        (icons::DATABASE, value, "Prompt cache retention")
    } else if rest.starts_with("TPS ") {
        (icons::LIGHTNING, rest, "Tokens per second")
    } else if rest.starts_with("TTFT ") {
        (icons::TIMER, rest, "Time to first token")
    } else if let Some(value) = rest.strip_prefix("ctx ") {
        (icons::STACK, value, "Context window usage")
    } else if let Some(value) = rest.strip_prefix("wall ") {
        (icons::CLOCK, value, "Wall time")
    } else if let Some(value) = rest.strip_prefix("Δ ") {
        (icons::HOURGLASS_MEDIUM, value, "Current request elapsed")
    } else if rest.contains("tok/s") {
        (icons::LIGHTNING, rest, "Effective request throughput")
    } else if rest.ends_with(" tok") {
        (icons::COINS, rest, "Tokens")
    } else {
        (icons::DOT_OUTLINE, rest, "Metric")
    };
    let hint = match (average, hint) {
        (true, "Prompt cache retention") => "Average prompt cache retention",
        (true, "Time to first token") => "Average time to first token",
        (_, hint) => hint,
    };
    (icon, value, hint)
}

pub fn empty_state(ui: &mut Ui, title: &str, hint: &str, cta: Option<&str>) -> bool {
    let mut clicked = false;
    ui.vertical_centered(|ui| {
        ui.add_space(SP_4);
        ui.label(h3(title));
        ui.label(muted(hint));
        if let Some(text) = cta {
            ui.add_space(SP_2);
            if primary_button(ui, text).clicked() {
                clicked = true;
            }
        }
    });
    clicked
}

/// Dense list row: transparent at rest, with an animated hover highlight and
/// a persistent fill when `selected`.
pub fn compact_row<R>(ui: &mut Ui, selected: bool, add: impl FnOnce(&mut Ui) -> R) -> Response {
    compact_row_with(ui, selected, None, add)
}

/// A semantic tint for a [`compact_row_with`] row: its resting `surface` and a
/// leading `stripe`, so the state does not rest on the fill alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowTone {
    pub surface: Color32,
    pub stripe: Color32,
}

/// Width of a tinted row's leading stripe.
const TONE_STRIPE_WIDTH: f32 = 3.0;

/// The fill a tinted row fades toward when hovered or selected: the shared
/// hover / selection color mixed halfway into the tint, so the row still reads
/// as its state and the pointer or selection still shows.
pub fn toned_row_target(surface: Color32, selected: bool) -> Color32 {
    let base = if selected {
        palette().ACTIVE_ROW
    } else {
        palette().HOVER_ROW
    };
    surface.lerp_to_gamma(base, 0.5)
}

/// [`compact_row`] whose resting fill is `tone.surface`, with a leading stripe
/// in `tone.stripe`. A selected tinted row keeps its tint and is outlined with
/// the accent color instead, so neither the selection nor the tint is lost.
pub fn compact_row_with<R>(
    ui: &mut Ui,
    selected: bool,
    tone: Option<RowTone>,
    add: impl FnOnce(&mut Ui) -> R,
) -> Response {
    let id = ui.next_auto_id();
    let mut prepared = Frame::new()
        .corner_radius(CornerRadius::same(R_SM))
        .inner_margin(Margin::symmetric(SP_2 as i8, 0))
        .begin(ui);
    let response = {
        let content = &mut prepared.content_ui;
        let width = content.available_width();
        content
            .allocate_ui_with_layout(
                egui::vec2(width, ROW_DENSE),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_min_size(egui::vec2(width, ROW_DENSE));
                    add(ui)
                },
            )
            .response
    };
    let hovered = ui.rect_contains_pointer(response.rect.expand2(egui::vec2(SP_2, 0.0)));
    let Some(tone) = tone else {
        prepared.frame.fill = row_fill(ui, id, hovered, selected);
        return prepared.end(ui);
    };
    let t = ui
        .ctx()
        .animate_bool_with_time(id.with("row-hover"), hovered || selected, HOVER_FADE);
    prepared.frame.fill = tone
        .surface
        .lerp_to_gamma(toned_row_target(tone.surface, selected), t);
    let response = prepared.end(ui);
    let rect = response.rect;
    let painter = ui.painter();
    painter.rect_filled(
        Rect::from_min_size(rect.min, egui::vec2(TONE_STRIPE_WIDTH, rect.height())),
        CornerRadius::same(R_SM),
        tone.stripe,
    );
    if selected {
        painter.rect_stroke(
            rect,
            CornerRadius::same(R_SM),
            egui::Stroke::new(1.0, palette().ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    response
}

/// Fills the rest of a row with a left-aligned, truncated, clickable label.
pub fn row_title(ui: &mut Ui, text: impl Into<egui::WidgetText>) -> Response {
    fill_label(ui, text, ROW_DENSE, Sense::click())
}

/// Allocates the remaining width of the current row and paints `text`
/// left-aligned and truncated in it. `Label` centers itself in sized or
/// justified allocations, which reads as a button rather than a list item.
pub fn fill_label(
    ui: &mut Ui,
    text: impl Into<egui::WidgetText>,
    height: f32,
    sense: Sense,
) -> Response {
    let width = ui.available_width().max(0.0);
    let galley = text.into().into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        width,
        egui::TextStyle::Body,
    );
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    let enabled = ui.is_enabled();
    let label = galley.job.text.clone();
    let elided = galley.elided;
    response.widget_info(|| WidgetInfo::labeled(Role::Label, enabled, &label));
    if ui.is_rect_visible(rect) {
        let pos = egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
        let color = if sense.senses_click() {
            ui.style().interact(&response).text_color()
        } else {
            ui.visuals().strong_text_color()
        };
        ui.painter().galley(pos, galley, color);
    }
    if elided {
        return response.on_hover_text(label);
    }
    response
}

/// How often a visible spinner moves. egui's `Spinner` asks for a repaint every
/// frame, which rebuilds the whole workbench at the display rate while anything
/// is running; this keeps the animation at a fraction of that cost.
pub const SPINNER_FRAME: std::time::Duration = std::time::Duration::from_millis(150);

/// A loading spinner the size of the style's interactive height.
#[track_caller]
pub fn spinner(ui: &mut Ui) -> Response {
    let size = ui.style().spacing.interact_size.y;
    spinner_with(ui, size, None)
}

/// A spinner of `size` points, in `color` or the strong text color.
#[track_caller]
pub fn spinner_with(ui: &mut Ui, size: f32, color: Option<Color32>) -> Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    response.widget_info(|| WidgetInfo::new(Role::ProgressIndicator));
    paint_spinner(ui, rect, color);
    response
}

/// A loading spinner's arc stroke width.
const SPINNER_STROKE_WIDTH: f32 = 3.0;

/// Paints the spinner arc in `rect` and schedules its next step when visible.
/// The repaint request carries the caller's location for frame diagnostics.
#[track_caller]
pub fn paint_spinner(ui: &Ui, rect: egui::Rect, color: Option<Color32>) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    ui.ctx().request_repaint_after(SPINNER_FRAME);
    let color = color.unwrap_or_else(|| ui.visuals().strong_text_color());
    let radius = rect.height().min(rect.width()) / 2.0 - 2.0;
    let points = (radius.round() as u32).clamp(8, 128);
    let time = ui.input(|input| input.time);
    let start = time * std::f64::consts::TAU;
    let end = start + 240f64.to_radians() * time.sin();
    let arc = (0..points)
        .map(|index| {
            let angle = egui::emath::lerp(start..=end, f64::from(index) / f64::from(points));
            let (sin, cos) = angle.sin_cos();
            rect.center() + radius * egui::vec2(cos as f32, sin as f32)
        })
        .collect();
    ui.painter().add(egui::Shape::line(
        arc,
        Stroke::new(SPINNER_STROKE_WIDTH, color),
    ));
}

/// The diameter of the spinner that stands in for a button's label, where the button has room.
const BUTTON_SPINNER_MAX: f32 = 16.0;
/// Its arc never gets shorter than this, so it never looks like a dot.
const BUTTON_SPINNER_MIN_SWEEP: f64 = 90.0;

/// The label of a button that waits: it takes the same room and shows nothing.
pub fn hidden_text(label: &str) -> egui::RichText {
    egui::RichText::new(label).color(Color32::TRANSPARENT)
}

/// Draws `button`, built as the idle one with its label [`hidden_text`], off and with a spinner
/// named `progress` inside it: the button keeps its size.
#[track_caller]
pub fn pending_button(ui: &mut Ui, button: Button<'_>, progress: &str) -> Response {
    let response = ui.add_enabled(false, button);
    button_spinner(ui, &response, progress);
    response.on_disabled_hover_text(progress)
}

/// An [`icon_button`] that waits: off, the same size, with a spinner named `progress` for its
/// icon.
#[track_caller]
pub fn pending_icon_button(ui: &mut Ui, icon: &str, label: &str, progress: &str) -> Response {
    let side = ROW_DENSE - SP_1;
    let button =
        ghost(icon_text(icon).color(Color32::TRANSPARENT)).min_size(egui::vec2(side, side));
    let response = pending_button(ui, button, progress);
    accessible(&response, label);
    response
}

/// A spinner inside `over`, which keeps its place and size.
#[track_caller]
pub fn button_spinner(ui: &Ui, over: &Response, progress: &str) {
    button_spinner_in(ui, over, progress, ui.visuals().strong_text_color());
}

/// [`button_spinner`] in `color`, over a button whose fill the text colour does not read on.
pub fn button_spinner_in(ui: &Ui, over: &Response, progress: &str, color: egui::Color32) {
    let room = over.rect.height().min(over.rect.width());
    let rect = egui::Rect::from_center_size(
        over.rect.center(),
        egui::Vec2::splat((room - 4.0).min(BUTTON_SPINNER_MAX)),
    );
    ui.interact(rect, over.id.with("spinner"), Sense::hover())
        .widget_info(|| WidgetInfo::labeled(Role::ProgressIndicator, true, progress));
    if !ui.is_rect_visible(rect) {
        return;
    }
    ui.ctx().request_repaint_after(SPINNER_FRAME);
    let time = ui.input(|input| input.time);
    let start = time * std::f64::consts::TAU;
    let sweep = (BUTTON_SPINNER_MIN_SWEEP + 150.0 * time.sin().abs()).to_radians();
    let radius = rect.width() / 2.0 - 1.0;
    let arc = (0..=16)
        .map(|step| {
            let (sin, cos) = (start + sweep * f64::from(step) / 16.0).sin_cos();
            rect.center() + radius * egui::vec2(cos as f32, sin as f32)
        })
        .collect();
    ui.painter()
        .add(egui::Shape::line(arc, Stroke::new(2.0, color)));
}

/// A line that says why a press did nothing, or that its outcome is not known.
pub fn status_line(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Label::new(egui::RichText::new(text).color(palette().WARNING_FG)).wrap())
}

/// [`status_line`]s of buttons that a change of the lines' height would move (their column
/// hangs from its lower edge): while one of them `waits`, the room the lines took before the
/// press is kept, so clearing the last reason moves nothing. `id` names the place.
pub fn status_lines_keeping_room<'a>(
    ui: &mut Ui,
    id: egui::Id,
    lines: impl IntoIterator<Item = &'a str>,
    waits: bool,
) {
    let top = ui.cursor().top();
    for line in lines {
        status_line(ui, line);
    }
    let taken = ui.cursor().top() - top;
    if !waits {
        ui.data_mut(|data| data.insert_temp(id, taken));
    } else if let Some(before) = ui.data(|data| data.get_temp::<f32>(id))
        && before > taken
    {
        ui.add_space(before - taken);
    }
}

/// [`status_line`]s under a button inside a scroll area, which may be at its lower edge: when
/// what they say changes, they are brought into view, once. `id` names the place.
pub fn status_lines_in_view(ui: &mut Ui, id: egui::Id, lines: &[&str]) {
    let mut last = None;
    for text in lines {
        last = Some(status_line(ui, text));
    }
    let said = lines.join("\n");
    let before = ui.data_mut(|data| {
        let before = data.get_temp::<String>(id);
        data.insert_temp(id, said.clone());
        before
    });
    if before.unwrap_or_default() != said
        && let Some(line) = last
    {
        line.scroll_to_me(None);
    }
}

/// egui paints a selected button's label and selected text in `selection.stroke`; where
/// that equals the selection fill, the label vanishes, so it takes the accent's foreground.
/// Graphite and High Contrast avoid that case by setting its selection stroke to the accent foreground.
pub fn selected_text_color(visuals: &egui::Visuals, on_accent: Color32) -> Color32 {
    if visuals.selection.stroke.color == visuals.selection.bg_fill {
        on_accent
    } else {
        visuals.selection.stroke.color
    }
}

/// The text colour of a label that shows a status by its colour. No status colour can be read on
/// the strong selection fill of Graphite and High Contrast, so there a selected label takes the
/// selection's own text colour. The other presets select with `SELECTED_ROW`, where it can be read.
pub fn status_label_color(visuals: &egui::Visuals, selected: bool, status: Color32) -> Color32 {
    let p = palette();
    if selected && visuals.selection.bg_fill != p.SELECTED_ROW {
        selected_text_color(visuals, p.ACCENT_FG)
    } else {
        status
    }
}

pub fn readable_selection(ui: &mut Ui) {
    let color = selected_text_color(ui.visuals(), palette().ACCENT_FG);
    ui.visuals_mut().selection.stroke.color = color;
}

/// A switch's track size; it is a pill, so its corner radius and the knob's travel follow
/// from the height.
const SWITCH_WIDTH: f32 = 32.0;
const SWITCH_HEIGHT: f32 = 18.0;
/// Gap between the knob and the track's edge.
const SWITCH_KNOB_INSET: f32 = 2.0;

/// A switch: `on` is flipped by a click. Its accessible name is `label`.
pub fn switch(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let (rect, mut response) =
        ui.allocate_exact_size(egui::vec2(SWITCH_WIDTH, SWITCH_HEIGHT), Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, *on, label));
    if ui.is_rect_visible(rect) {
        let p = palette();
        let track = match (*on, enabled) {
            (true, true) => p.ACCENT,
            (true, false) => p.ACCENT.gamma_multiply(0.5),
            (false, _) => p.INPUT,
        };
        let knob = if *on { p.ACCENT_FG } else { p.TEXT_MUTED };
        let half = SWITCH_HEIGHT / 2.0;
        ui.painter().rect_filled(rect, half, track);
        let x = if *on {
            rect.right() - half
        } else {
            rect.left() + half
        };
        ui.painter().circle_filled(
            egui::pos2(x, rect.center().y),
            half - SWITCH_KNOB_INSET,
            knob,
        );
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[cfg(test)]
mod tests {
    use super::{metric_parts, selected_text_color};
    use crate::theme::icons;
    use crate::theme::style::{ThemePreset, visuals_for};
    use crate::theme::tokens::Palette;

    // Given: each preset's visuals / When: a selected label's colour is chosen
    // Then: Graphite and High Contrast provide the accent foreground directly, while other presets
    // keep their stroke.
    #[test]
    fn selected_labels_stay_readable_in_every_preset() {
        let on_accent = Palette::graphite().ACCENT_FG;
        for preset in [ThemePreset::Graphite, ThemePreset::HighContrast] {
            assert_eq!(
                selected_text_color(&visuals_for(preset), on_accent),
                on_accent,
                "{preset:?}"
            );
        }
        for preset in [ThemePreset::TokyoNight, ThemePreset::CatppuccinMocha] {
            let visuals = visuals_for(preset);
            assert_eq!(
                selected_text_color(&visuals, on_accent),
                visuals.selection.stroke.color,
                "{preset:?}"
            );
        }
    }

    #[test]
    fn metric_parts_strip_textual_prefixes_into_icons() {
        assert_eq!(
            metric_parts("cache 99% (avg 97%)"),
            (icons::DATABASE, "99% (avg 97%)", "Prompt cache retention")
        );
        assert_eq!(
            metric_parts("avg cache 97.0%"),
            (icons::DATABASE, "97.0%", "Average prompt cache retention")
        );
        assert_eq!(
            metric_parts("avg TTFT 300ms"),
            (icons::TIMER, "TTFT 300ms", "Average time to first token")
        );
        assert_eq!(
            metric_parts("$0.414"),
            (icons::CURRENCY_DOLLAR, "0.414", "Cost")
        );
        assert_eq!(
            metric_parts("— tok/s"),
            (icons::LIGHTNING, "— tok/s", "Effective request throughput")
        );
        assert_eq!(
            metric_parts("TPS avg ~75.0 tok/s"),
            (icons::LIGHTNING, "TPS avg ~75.0 tok/s", "Tokens per second")
        );
        assert_eq!(metric_parts("wall 12s"), (icons::CLOCK, "12s", "Wall time"));
    }

    #[test]
    fn tps_and_ttft_stay_distinguishable_in_the_drawn_text() {
        use egui_kittest::{Harness, kittest::Queryable};
        let mut harness = Harness::builder().allow_missing_glyphs().build_ui(|ui| {
            super::metric_detailed(ui, "TPS avg ~75.0 tok/s", "both rates", false);
            super::metric_detailed(ui, "TTFT avg 1.2s", "ttft", false);
        });
        harness.run();
        for label in ["TPS avg ~75.0 tok/s", "TTFT avg 1.2s"] {
            harness.get_by_label(label);
        }
    }

    #[test]
    fn copy_id_button_names_its_action_and_copies_the_hidden_value() {
        use egui_kittest::{Harness, kittest::Queryable};
        // Given: an ID rendered only as a copy button.
        let mut harness = Harness::builder().allow_missing_glyphs().build_ui(|ui| {
            super::copy_id_button(ui, "Copy run ID", "run-42");
        });
        harness.run();
        // Then: the action, not the raw value, is its accessible name.
        assert!(harness.query_by_label("run-42").is_none());
        // When: activated.
        harness.get_by_label("Copy run ID").click();
        harness.step();
        // Then: the full value reaches the clipboard.
        assert!(harness.output().platform_output.commands.iter().any(
            |command| matches!(command, egui::OutputCommand::CopyText(text) if text == "run-42")
        ));
    }

    fn repaint_delay(ctx: &egui::Context, add: impl FnMut(&mut egui::Ui)) -> std::time::Duration {
        let mut output = ctx.run_ui(egui::RawInput::default(), add);
        output.textures_delta.clear();
        output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    }

    #[test]
    fn spinner_schedules_its_next_step_instead_of_repainting_every_frame() {
        // Given: a context that has settled after its start-up repaints.
        let ctx = egui::Context::default();
        assert!(
            (0..10).any(|_| repaint_delay(&ctx, |_| {}) == std::time::Duration::MAX),
            "an empty UI never settled"
        );
        // When: only a spinner is visible.
        let delay = repaint_delay(&ctx, |ui| {
            super::spinner(ui);
        });
        // Then: it waits for its next animation step; egui's own spinner would not.
        assert_eq!(delay, super::SPINNER_FRAME);
        let egui_delay = repaint_delay(&ctx, |ui| {
            ui.add(egui::Spinner::new());
        });
        assert_eq!(egui_delay, std::time::Duration::ZERO);
    }

    // Given: a switch off and on / When: drawn
    // Then: the track is 32x18 with radius 9; the knob has radius 7 and sits 9 in from the
    //       end it is at
    #[test]
    fn switch_keeps_its_geometry() {
        use egui_kittest::Harness;
        for on in [false, true] {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .build_ui(move |ui| {
                    let mut value = on;
                    super::switch(ui, &mut value, "Option");
                });
            harness.run_steps(2);
            let shapes: Vec<_> = harness
                .output()
                .shapes
                .iter()
                .map(|clipped| &clipped.shape)
                .collect();
            let track = shapes
                .iter()
                .find_map(|shape| match shape {
                    egui::Shape::Rect(rect)
                        if rect.rect.size() == egui::vec2(32.0, 18.0)
                            && rect.corner_radius != egui::CornerRadius::ZERO =>
                    {
                        Some(rect)
                    }
                    _ => None,
                })
                .expect("track");
            assert_eq!(track.corner_radius, egui::CornerRadius::same(9));
            let knob = shapes
                .iter()
                .find_map(|shape| match shape {
                    egui::Shape::Circle(circle) => Some(circle),
                    _ => None,
                })
                .expect("knob");
            assert_eq!(knob.radius, 7.0);
            let expected = if on {
                track.rect.right() - 9.0
            } else {
                track.rect.left() + 9.0
            };
            assert_eq!(knob.center.x, expected, "on={on}");
        }
    }

    // Given: a state badge frame / Then: it is the R_SM outline with 4px sides, filled only
    //        when asked
    #[test]
    fn state_badge_frame_is_an_outline_that_fills_on_request() {
        use crate::theme::tokens::{R_SM, STATUS_STROKE};
        use egui::{Color32, CornerRadius, Margin, Stroke};
        let accent = Color32::from_rgb(1, 2, 3);
        let open = super::state_badge_frame(accent, false);
        assert_eq!(open.fill, Color32::TRANSPARENT);
        let filled = super::state_badge_frame(accent, true);
        assert_eq!(filled.fill, accent);
        for frame in [open, filled] {
            assert_eq!(frame.stroke, Stroke::new(STATUS_STROKE, accent));
            assert_eq!(frame.corner_radius, CornerRadius::same(R_SM));
            assert_eq!(frame.inner_margin, Margin::symmetric(4, 0));
        }
    }

    #[test]
    fn spinner_paints_an_arc_and_reports_a_progress_indicator() {
        use egui_kittest::{Harness, kittest::Queryable};
        let mut harness = Harness::builder().allow_missing_glyphs().build_ui(|ui| {
            super::spinner_with(ui, 16.0, Some(egui::Color32::RED));
        });
        harness.run_steps(2);
        harness.get_by_role(egui::accesskit::Role::ProgressIndicator);
        assert!(harness.output().shapes.iter().any(|shape| matches!(
            &shape.shape,
            egui::Shape::Path(path)
                if !path.closed && path.stroke.color == egui::epaint::ColorMode::Solid(egui::Color32::RED)
                    && path.stroke.width == 3.0
        )));
    }

    // Given: a failure reason in Japanese that no template knows, and one already in English
    // When: each is shown as a reason label
    // Then: the Japanese one reads as the generic English line with the original on hover; the
    // English one is shown as it is
    #[test]
    fn a_reason_in_another_language_is_english_with_the_original_on_hover() {
        use egui_kittest::{Harness, kittest::Queryable};
        let raw = "未知の保存エラー";
        let mut harness = Harness::builder().allow_missing_glyphs().build_ui(|ui| {
            super::reason_label(ui, egui::Color32::RED, raw);
            super::reason_label_with(ui, egui::Color32::RED, "plain failure", |shown| {
                format!("Could not save: {shown}")
            });
        });
        harness.run_steps(2);
        assert!(harness.query_by_label(raw).is_none());
        harness.get_by_label("Could not save: plain failure");
        harness
            .get_by_label(crate::model::failure_text::UNTRANSLATED)
            .hover();
        harness.run_steps(5);
        harness.get_by_label(raw);
    }

    // Given: a small window with a control before and after an ⓘ
    // Then: the mark's description is its explanation from the first frame while its name stays
    //       short; Tab to it shows the explanation, Tab past it hides it, and hovering it while
    //       it has focus still shows it once
    #[test]
    fn info_mark_describes_itself_and_shows_on_keyboard_focus() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::{NodeT, Queryable};
        const ABOUT: &str = "Starts only after a minute idle. Set the delay per model.";
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(240.0, 120.0))
            .build_ui(|ui| {
                crate::theme::install(ui.ctx());
                ui.horizontal(|ui| {
                    let _ = ui.button("Before");
                    super::info_mark(ui, "About idle", ABOUT);
                    let _ = ui.button("After");
                });
            });
        harness.run_steps(2);
        let tooltips = |harness: &egui_kittest::Harness<'_>| {
            harness
                .query_all_by_role_and_label(Role::Label, ABOUT)
                .count()
        };

        let mark = harness.get_by_label("About idle");
        let node = mark.accesskit_node();
        assert_eq!(node.description().as_deref(), Some(ABOUT));
        assert_eq!(tooltips(&harness), 0, "not shown while nobody is on it");

        harness.key_press(egui::Key::Tab);
        harness.run_steps(3);
        assert_eq!(tooltips(&harness), 0, "the control before it has focus");
        harness.key_press(egui::Key::Tab);
        harness.run_steps(3);
        assert_eq!(tooltips(&harness), 1, "the mark has focus");

        harness.get_by_label("About idle").hover();
        harness.run_steps(8);
        assert_eq!(tooltips(&harness), 1, "focus and hover show it once");

        harness.get_by_label("Before").hover();
        harness.run_steps(3);
        harness.key_press(egui::Key::Tab);
        harness.run_steps(3);
        assert_eq!(tooltips(&harness), 0, "focus moved on");
        let mark = harness.get_by_label("About idle");
        let node = mark.accesskit_node();
        assert_eq!(node.description().as_deref(), Some(ABOUT));
    }
}
