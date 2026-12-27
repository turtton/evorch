//! Composer model button and the modal it opens: a fuzzy search over provider
//! and model names, then the options of the model picked (reasoning effort, speed and
//! Daybreak), drawn from the choices the model is listed with and applied together.

use egui::{Key, Modifiers};
use workbench_protocol::commands::ModelPreference;
use workbench_protocol::model_attributes::DaybreakAccess;

use crate::model::model_attributes::{Offer, daybreak_label, speed_label};
use crate::model::model_picker::{
    ModelPickerState, OptionAxis, PickerRow, PickerStage, ProfileSummary, display_name,
    option_choices, picker_rows, preference_label, same_model, selection_label,
};
use crate::theme::text::{h3, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{button_spinner, hidden_text, primary_button, surface_frame, switch};

#[derive(Clone, Copy)]
pub struct ModelPickerContext<'a> {
    pub profiles: &'a [ProfileSummary],
    pub preference: Option<&'a ModelPreference>,
    /// The role's routed model, shown while no explicit preference is set.
    pub default_model: Option<&'a str>,
    pub enabled: bool,
    pub suggest_effort: bool,
}

/// Search box of the model list.
pub const SEARCH_LABEL: &str = "Search providers and models";
/// Model list entry that clears the explicit selection.
pub const AUTOMATIC_LABEL: &str = "Automatic routing";
/// Effort entry that sends no explicit effort.
pub const DEFAULT_EFFORT_LABEL: &str = "Default";
/// Accessible name of the effort slider.
pub const EFFORT_HEADING: &str = "Reasoning effort";
/// Accessible name of a speed slider.
pub const SPEED_LABEL: &str = "Speed";
/// Accessible name of a Daybreak slider.
pub const DAYBREAK_LABEL: &str = "Daybreak";
/// Heading of the options step.
pub const OPTIONS_HEADING: &str = "Options";
/// The button that makes the options the selection.
pub const APPLY_LABEL: &str = "Apply";
/// Said after an Apply that found a chosen value no longer offered.
pub const STALE_OPTIONS: &str =
    "The model list changed: an option you chose is no longer offered. Choose again.";

/// How the model button sits in its row.
#[derive(Clone, Copy, Default)]
pub struct ButtonStyle<'a> {
    /// Widest the button may be. A longer name is elided with an ellipsis; without
    /// a cap the button may fill the row.
    pub max_width: Option<f32>,
    /// Appended to the button's hover text on its own line.
    pub hover_note: Option<&'a str>,
    /// The last choice is not settled: the button is off and shows a spinner of this name for
    /// its label.
    pub progress: Option<&'a str>,
}

/// [`model_picker`] with the button's width capped and its hover text extended.
pub fn model_picker_with(
    ui: &mut egui::Ui,
    context: ModelPickerContext<'_>,
    state: &mut ModelPickerState,
    style: ButtonStyle<'_>,
) -> Option<Option<ModelPreference>> {
    let enabled = context.enabled && !context.profiles.is_empty() && style.progress.is_none();
    let label = context
        .preference
        .map(|preference| selection_label(preference, context.profiles))
        .or_else(|| context.default_model.map(str::to_owned))
        .unwrap_or_else(|| "Select model".into());
    // Keys act on the modal only when it was already open; the Enter that pressed
    // this button must not also pick a row.
    let was_open = state.open;
    // The label may be a display name: the hover always names the profile and model ID.
    let mut hover = "Choose the model and its options".to_owned();
    if let Some(preference) = context.preference {
        hover = format!("{}\n{hover}", preference_label(preference));
    }
    if let Some(note) = style.hover_note {
        hover = format!("{hover}\n{note}");
    }
    let button = match style.progress {
        Some(_) => egui::Button::new(hidden_text(&label)),
        None => egui::Button::new(&label),
    }
    .truncate();
    let button = match style.max_width {
        // The slot is allocated in the row's own layout, so a button that does not
        // fit beside its neighbours moves to the next row of a wrapping one.
        Some(max) => {
            let font = egui::TextStyle::Button.resolve(ui.style());
            let natural = ui
                .painter()
                .layout_no_wrap(label.clone(), font, egui::Color32::PLACEHOLDER)
                .size()
                .x
                + 2.0 * ui.spacing().button_padding.x
                + 2.0;
            // Nor wider than the row, or a pane narrower than `max` would cut it off.
            let width = natural.min(max).min(ui.available_width());
            let slot = egui::vec2(width, ui.spacing().interact_size.y);
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            ui.allocate_ui_with_layout(slot, layout, |ui| ui.add_enabled(enabled, button))
                .inner
        }
        None => ui.add_enabled(enabled, button),
    }
    .on_hover_text(hover);
    let button = match style.progress {
        Some(progress) => {
            button_spinner(ui, &button, progress);
            button.on_disabled_hover_text(progress)
        }
        None => button,
    };
    if button.clicked() {
        state.open(context.preference, context.profiles);
    }
    if !enabled {
        state.close();
    }
    if state.open {
        return picker_modal(ui.ctx(), context, state, was_open);
    }
    None
}

fn picker_modal(
    ctx: &egui::Context,
    context: ModelPickerContext<'_>,
    state: &mut ModelPickerState,
    accept_keys: bool,
) -> Option<Option<ModelPreference>> {
    let options = matches!(state.stage, PickerStage::Options { .. });
    let keys = accept_keys.then(|| read_keys(ctx, options));
    if keys.is_some_and(|keys| keys.escape) {
        // Esc in the options step drops the draft: nothing is chosen.
        match state.stage {
            PickerStage::Models => state.close(),
            PickerStage::Options { .. } => state.back(),
        }
        if !state.open {
            return None;
        }
    }
    let mut chosen = None;
    let modal = egui::Modal::new(egui::Id::unique("model-picker"))
        .backdrop_color(palette().OVERLAY)
        .frame(picker_frame())
        .show(ctx, |ui| {
            ui.set_width((ctx.viewport_rect().width() * 0.5).min(PICKER_MAX_WIDTH) - SP_4 * 2.0);
            ui.spacing_mut().item_spacing = egui::vec2(SP_2, SP_2);
            chosen = match state.stage {
                PickerStage::Models => models_step(ui, context, state, keys),
                PickerStage::Options { .. } => options_step(ui, context, state, keys),
            };
        });
    if chosen.is_none() && state.open && modal.should_close() {
        state.close();
    }
    chosen
}

#[derive(Clone, Copy, Default)]
struct Keys {
    up: bool,
    down: bool,
    enter: bool,
    /// Closes the model list; in the options step it returns to the list.
    escape: bool,
    /// Change the focused option (the options step only: the search box keeps them).
    left: bool,
    right: bool,
}

/// Takes the picker's keys out of the frame so that nothing drawn after it, such
/// as the composer below, also reacts to them.
fn read_keys(ctx: &egui::Context, options: bool) -> Keys {
    let press =
        |key| crate::core_client::web_shell::dom::consume_key_any(ctx, Modifiers::NONE, key);
    Keys {
        up: press(Key::ArrowUp),
        down: press(Key::ArrowDown),
        enter: press(Key::Enter),
        escape: press(Key::Escape),
        left: options && press(Key::ArrowLeft),
        right: options && press(Key::ArrowRight),
    }
}

/// Moves a highlight by the arrow keys, wrapping around `len` rows.
fn step(selected: usize, len: usize, keys: Keys) -> usize {
    if len == 0 {
        return 0;
    }
    let selected = selected.min(len - 1);
    if keys.down {
        (selected + 1) % len
    } else if keys.up {
        (selected + len - 1) % len
    } else {
        selected
    }
}

fn models_step(
    ui: &mut egui::Ui,
    context: ModelPickerContext<'_>,
    state: &mut ModelPickerState,
    keys: Option<Keys>,
) -> Option<Option<ModelPreference>> {
    // The window's height less the frame is all the modal may take; it is what the list's
    // available height is measured against (a modal's own is its previous size).
    ui.set_max_height(
        (ui.ctx().content_rect().height() - picker_frame().total_margin().sum().y).max(0.0),
    );
    ui.label(h3("Select model"));
    let width = ui.available_width();
    let changed = if let Some(line) = crate::core_client::web_shell::dom::line(
        ui,
        ("model-picker-search", SEARCH_LABEL, SEARCH_LABEL),
        state.focus_query,
        &mut state.query,
        width,
    ) {
        state.focus_query = false;
        line.edit.changed
    } else {
        let search = ui.add(
            egui::TextEdit::singleline(&mut state.query)
                .id(egui::Id::unique("model-picker-search"))
                .hint_text(SEARCH_LABEL)
                .desired_width(f32::INFINITY),
        );
        search.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, SEARCH_LABEL));
        if state.focus_query {
            search.request_focus();
            state.focus_query = false;
        }
        search.changed()
    };
    if changed {
        state.selected = 0;
    }
    let rows = picker_rows(context.profiles, &state.query);
    let keys = keys.unwrap_or_default();
    let moved = keys.up || keys.down;
    state.selected = step(state.selected, rows.len(), keys);
    let mut chosen = None;
    if rows.is_empty() {
        ui.label(muted("No matching models"));
    }
    // Wanted: a tall list when the window allows; what is left under the title and the
    // search box when it does not, so that every model can be reached and clicked.
    egui::ScrollArea::vertical()
        .max_height(picker_list_height(ui.ctx().viewport_rect().height()))
        .min_scrolled_height(0.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (index, row) in rows.iter().enumerate() {
                let (text, detail, current) = row_texts(row, context.preference);
                let response = picker_row(ui, index == state.selected, &text, &detail, current);
                if response.hovered()
                    && response
                        .ctx
                        .input(|i| i.pointer.delta() != egui::Vec2::ZERO)
                {
                    state.selected = index;
                }
                if moved && index == state.selected {
                    response.scroll_to_me(None);
                }
                if response.clicked() {
                    chosen = Some(index);
                }
            }
        });
    if keys.enter && chosen.is_none() && !rows.is_empty() {
        chosen = Some(state.selected);
    }
    let row = rows.get(chosen?)?;
    state.choose_row(
        row,
        context.preference,
        context.profiles,
        context.suggest_effort,
    )
}

/// Text, provider type, and whether the row is the current selection.
fn row_texts(row: &PickerRow, current: Option<&ModelPreference>) -> (String, String, bool) {
    match row {
        PickerRow::Automatic => (AUTOMATIC_LABEL.into(), String::new(), current.is_none()),
        PickerRow::Model(option) => (
            match &option.display_name {
                Some(name) => format!("{name} ({})", preference_label(&option.preference)),
                None => preference_label(&option.preference),
            },
            option.provider.into(),
            current.is_some_and(|current| same_model(current, &option.preference)),
        ),
    }
}

/// Detail text of a row: the provider type, then a marker on the current selection.
fn detail_text(detail: &str, current: bool) -> String {
    match (detail.is_empty(), current) {
        (true, true) => "current".to_owned(),
        (true, false) => String::new(),
        (false, true) => format!("{detail} · current"),
        (false, false) => detail.to_owned(),
    }
}

/// Where a row's two texts go. The detail keeps its own width at the right and the
/// name takes what is left, so a long name is elided instead of running into it.
struct RowLayout {
    name: std::sync::Arc<egui::Galley>,
    name_pos: egui::Pos2,
    detail: std::sync::Arc<egui::Galley>,
    detail_pos: egui::Pos2,
}

/// One line of text no wider than `width`, ending in an ellipsis when it was cut.
fn elided(
    ui: &egui::Ui,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple(text.to_owned(), font, color, width);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    ui.painter().layout_job(job)
}

fn layout_row(ui: &egui::Ui, rect: egui::Rect, text: &str, detail: &str) -> RowLayout {
    let inner = rect.shrink2(egui::vec2(SP_2, 0.0));
    let detail = elided(
        ui,
        detail,
        egui::FontId::proportional(FONT_SMALL),
        palette().TEXT_MUTED,
        inner.width() * ROW_DETAIL_MAX_SHARE,
    );
    let detail_width = detail.size().x;
    let gap = if detail_width > 0.0 { SP_3 } else { 0.0 };
    let name_width = (inner.width() - detail_width - gap).max(0.0);
    let name = elided(
        ui,
        text,
        egui::FontId::proportional(FONT_BODY),
        palette().TEXT,
        name_width,
    );
    let name_pos = egui::pos2(inner.left(), rect.center().y - name.size().y / 2.0);
    let detail_pos = egui::pos2(
        inner.right() - detail_width,
        rect.center().y - detail.size().y / 2.0,
    );
    RowLayout {
        name,
        name_pos,
        detail,
        detail_pos,
    }
}

/// A full-width selectable row: the name on the left, elided when long, and the
/// provider type on the right.
fn picker_row(
    ui: &mut egui::Ui,
    highlighted: bool,
    text: &str,
    detail: &str,
    current: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), ROW_DENSE),
        egui::Sense::click(),
    );
    let enabled = ui.is_enabled();
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, highlighted, text));
    if ui.is_rect_visible(rect) {
        let fill = if highlighted {
            palette().SELECTED_ROW
        } else if response.hovered() {
            palette().HOVER_ROW
        } else {
            egui::Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(R_SM), fill);
        let layout = layout_row(ui, rect, text, &detail_text(detail, current));
        ui.painter()
            .galley(layout.name_pos, layout.name, palette().TEXT);
        ui.painter()
            .galley(layout.detail_pos, layout.detail, palette().TEXT_MUTED);
    }
    response
}

/// The options step: one row per option the model has a choice of, edited as a draft that
/// Apply (or Enter) makes the selection and Back (or Esc) drops.
fn options_step(
    ui: &mut egui::Ui,
    context: ModelPickerContext<'_>,
    state: &mut ModelPickerState,
    keys: Option<Keys>,
) -> Option<Option<ModelPreference>> {
    let keys = keys.unwrap_or_default();
    let profiles = context.profiles;
    if keys.up || keys.down {
        state.move_focus(profiles, keys.down);
    }
    if keys.left || keys.right {
        state.step_value(profiles, keys.right);
    }
    let refused = state.refused;
    let PickerStage::Options {
        draft,
        initial,
        focus,
        ..
    } = &mut state.stage
    else {
        return None;
    };
    let choices = option_choices(initial, profiles);
    let axes = choices.axes();
    ui.label(h3(OPTIONS_HEADING));
    let mut back = false;
    ui.horizontal(|ui| {
        ui.label(muted(model_title(draft, profiles)));
        back = ui.small_button("Back").clicked();
    });
    for (index, axis) in axes.iter().enumerate() {
        let focused = index == *focus;
        let changed = match axis {
            OptionAxis::Effort => {
                let mut position = choices
                    .efforts
                    .iter()
                    .position(|effort| *effort == draft.reasoning_effort)
                    .unwrap_or(0);
                let name = draft
                    .reasoning_effort
                    .clone()
                    .unwrap_or_else(|| DEFAULT_EFFORT_LABEL.to_owned());
                let moved = discrete_slider(
                    ui,
                    &name,
                    EFFORT_HEADING,
                    &mut position,
                    choices.efforts.len(),
                    focused,
                );
                if moved {
                    draft.reasoning_effort = choices.efforts[position].clone();
                }
                moved
            }
            OptionAxis::Speed => {
                let values: Vec<_> = choices.speeds.iter().map(|(value, _)| *value).collect();
                let changed = attribute_row(
                    ui,
                    SPEED_LABEL,
                    &values,
                    &mut draft.speed,
                    speed_label,
                    focused,
                );
                let offer = choices
                    .speeds
                    .iter()
                    .find(|(value, _)| *value == draft.speed)
                    .map(|(_, offer)| *offer);
                diagnostic(ui, speed_label(draft.speed), offer);
                changed
            }
            OptionAxis::Daybreak => {
                let values: Vec<_> = choices.daybreaks.iter().map(|(value, _)| *value).collect();
                let changed = attribute_row(
                    ui,
                    DAYBREAK_LABEL,
                    &values,
                    &mut draft.daybreak,
                    |value| match value {
                        DaybreakAccess::Off => "Daybreak off",
                        DaybreakAccess::Blue => "Daybreak Blue",
                        DaybreakAccess::Red => "Daybreak Red",
                    },
                    focused,
                );
                let offer = choices
                    .daybreaks
                    .iter()
                    .find(|(value, _)| *value == draft.daybreak)
                    .map(|(_, offer)| *offer);
                diagnostic(
                    ui,
                    &format!("Daybreak {}", daybreak_label(draft.daybreak)),
                    offer,
                );
                changed
            }
        };
        if changed {
            *focus = index;
        }
    }
    if refused {
        ui.label(
            egui::RichText::new(STALE_OPTIONS)
                .size(FONT_SMALL)
                .color(palette().WARNING_FG),
        );
    }
    let mut apply = false;
    ui.horizontal(|ui| {
        ui.label(muted("Applies to next message"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            apply = primary_button(ui, APPLY_LABEL).clicked();
        });
    });
    if back {
        state.back();
        return None;
    }
    if apply || keys.enter {
        return state.apply(profiles);
    }
    None
}

/// The model the options are for: its display name when the list gave one, and always the
/// profile and model ID that tell it apart.
fn model_title(model: &ModelPreference, profiles: &[ProfileSummary]) -> String {
    match display_name(model, profiles) {
        Some(name) => format!("{name} · {}", preference_label(model)),
        None => preference_label(model),
    }
}

/// One attribute row: a switch for two values (named by the one that is not the default), a
/// slider named by the chosen value for more.
fn attribute_row<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    name: &str,
    values: &[T],
    selected: &mut T,
    label: impl Fn(T) -> &'static str,
    focused: bool,
) -> bool {
    if let [off, on] = values {
        let mut checked = *selected == *on;
        let changed = ui
            .horizontal(|ui| {
                let response = switch(ui, &mut checked, label(*on));
                focus_ring(ui, &response, focused);
                ui.label(label(*on));
                response.changed()
            })
            .inner;
        if changed {
            *selected = if checked { *on } else { *off };
        }
        return changed;
    }
    let mut position = values
        .iter()
        .position(|value| value == selected)
        .unwrap_or(0);
    let moved = discrete_slider(
        ui,
        label(*selected),
        name,
        &mut position,
        values.len(),
        focused,
    );
    if moved {
        *selected = values[position];
    }
    moved
}

/// `<value>:` and a slider over `count` steps; the slider's accessible name is `name`.
fn discrete_slider(
    ui: &mut egui::Ui,
    value: &str,
    name: &str,
    position: &mut usize,
    count: usize,
    focused: bool,
) -> bool {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(OPTION_LABEL_WIDTH, ui.spacing().interact_size.y),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(OPTION_LABEL_WIDTH);
                ui.add(egui::Label::new(format!("{value}:")).truncate());
            },
        );
        // The theme draws the rail in the color of this surface: give it the border color, and
        // fill up to the handle with the accent, so the steps can be seen.
        ui.visuals_mut().widgets.inactive.bg_fill = palette().BORDER;
        ui.spacing_mut().slider_width = SLIDER_WIDTH;
        let response = ui.add(
            egui::Slider::new(position, 0..=count.saturating_sub(1))
                .show_value(false)
                .trailing_fill(true)
                .step_by(1.0),
        );
        let enabled = response.enabled();
        let at = *position as f64;
        response.widget_info(|| egui::WidgetInfo::slider(enabled, at, name));
        focus_ring(ui, &response, focused);
        response.changed()
    })
    .inner
}

/// Marks the row the arrow keys change.
fn focus_ring(ui: &egui::Ui, response: &egui::Response, focused: bool) {
    if focused {
        ui.painter().rect_stroke(
            response.rect.expand(2.0),
            egui::CornerRadius::same(R_SM),
            egui::Stroke::new(1.0, palette().ACCENT),
            egui::StrokeKind::Outside,
        );
    }
}

/// Why a kept value cannot be chosen anew, under its row.
fn diagnostic(ui: &mut egui::Ui, value: &str, offer: Option<Option<Offer>>) {
    let reason = match offer {
        Some(Some(offer)) => offer.reason(),
        Some(None) => Some("This model's connection cannot send it"),
        None => None,
    };
    if let Some(reason) = reason {
        ui.add(
            egui::Label::new(
                egui::RichText::new(format!(
                    "{value}: {reason}. It is kept until you change it."
                ))
                .size(FONT_SMALL)
                .color(palette().WARNING_FG),
            )
            .wrap(),
        );
    }
}

/// Width of the `<value>:` text before a slider, so the sliders line up.
const OPTION_LABEL_WIDTH: f32 = 120.0;
/// Long enough that each step of three is a clear stop.
const SLIDER_WIDTH: f32 = 160.0;
/// Modal content width limit; the modal is narrower on small windows.
const PICKER_MAX_WIDTH: f32 = 560.0;
/// The height wanted for the model list before it scrolls grows with the window, between
/// these; a window too short for it gets what is left of it.
pub(crate) const PICKER_LIST_MIN_HEIGHT: f32 = 360.0;
const PICKER_LIST_MAX_HEIGHT: f32 = 720.0;
/// Share of the window's height the list may take; the title, the search box and the
/// modal's padding use the rest.
const PICKER_LIST_WINDOW_SHARE: f32 = 0.6;

fn picker_frame() -> egui::Frame {
    surface_frame(palette().SURFACE_RAISED)
}

fn picker_list_height(window_height: f32) -> f32 {
    (window_height * PICKER_LIST_WINDOW_SHARE).clamp(PICKER_LIST_MIN_HEIGHT, PICKER_LIST_MAX_HEIGHT)
}
/// Largest share of a row's width the detail may take before it is cut short.
const ROW_DETAIL_MAX_SHARE: f32 = 0.4;

#[cfg(test)]
mod tests {
    use super::*;

    /// Lays out one row of `width` and returns it with the row's rectangle.
    fn layout(width: f32, text: &str, detail: &str) -> (RowLayout, egui::Rect) {
        let mut laid_out = None;
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .build_ui(|ui| {
                crate::theme::install(ui.ctx());
                let rect =
                    egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(width, ROW_DENSE));
                laid_out = Some((layout_row(ui, rect, text, detail), rect));
            });
        harness.run();
        drop(harness);
        laid_out.expect("the UI ran once")
    }

    // The list is as tall as the window allows between its bounds: no shorter than before on
    // the smallest window, taller on larger ones, and capped on very tall ones.
    #[test]
    fn the_model_list_grows_with_the_window_between_its_bounds() {
        assert_eq!(picker_list_height(600.0), PICKER_LIST_MIN_HEIGHT);
        assert_eq!(picker_list_height(900.0), 540.0);
        assert!(picker_list_height(900.0) > picker_list_height(700.0));
        assert_eq!(picker_list_height(3000.0), PICKER_LIST_MAX_HEIGHT);
    }

    #[test]
    fn long_names_are_elided_and_never_overlap_the_detail() {
        // (width, name, detail, name is cut)
        let long = "profile / a-very-long-model-name-that-keeps-going-and-going-and-going";
        for (width, name, detail, cut) in [
            (
                400.0,
                "local / model-b",
                "openai-compatible · current",
                false,
            ),
            (400.0, long, "openai-compatible · current", true),
            (160.0, long, "anthropic-subscription · current", true),
            (400.0, long, "", true),
        ] {
            let (row, rect) = layout(width, name, detail);
            let name_rect = egui::Rect::from_min_size(row.name_pos, row.name.size());
            let detail_rect = egui::Rect::from_min_size(row.detail_pos, row.detail.size());
            assert_eq!(row.name.elided, cut, "{name:?} in {width}");
            assert!(rect.contains_rect(name_rect), "{name:?} in {width}");
            assert!(rect.contains_rect(detail_rect), "{detail:?} in {width}");
            if !detail.is_empty() {
                assert!(
                    name_rect.right() < detail_rect.left(),
                    "name {name_rect:?} overlaps detail {detail_rect:?} in {width}"
                );
            }
        }
    }

    mod options {
        use super::*;
        use egui::accesskit::Role;
        use egui_kittest::kittest::{NodeT, Queryable};
        use std::collections::BTreeMap;
        use workbench_protocol::model_attributes::{AttributeReach, ModelSpeed};
        use workbench_protocol::namespaces::settings::{
            CapabilityState::{self, Supported, Unsupported},
            ModelCapabilities, ProviderKind,
        };

        struct Picker {
            profiles: Vec<ProfileSummary>,
            current: Option<ModelPreference>,
            state: ModelPickerState,
            chosen: Vec<Option<ModelPreference>>,
        }

        fn caps(id: &str, [fast, ultrafast, blue, red]: [CapabilityState; 4]) -> ModelCapabilities {
            ModelCapabilities {
                id: id.into(),
                display_name: Some(format!("Model {id}")),
                reasoning_efforts: vec![],
                default_reasoning_effort: None,
                fast,
                ultrafast,
                daybreak_blue: blue,
                daybreak_red: red,
            }
        }

        /// A Codex profile whose list says `two` offers fast and Blue (and has two efforts),
        /// `three` everything (and no effort); and a profile that sends neither.
        fn profiles() -> Vec<ProfileSummary> {
            vec![
                ProfileSummary {
                    name: "codex".into(),
                    provider_type: ProviderKind::OpenaiCodex,
                    models: vec!["two".into(), "three".into()],
                    default_model: Some("two".into()),
                    effort_levels: [
                        ("two".to_owned(), vec!["low".to_owned(), "high".to_owned()]),
                        ("three".to_owned(), vec![]),
                    ]
                    .into(),
                    attributes: AttributeReach {
                        fast: true,
                        catalog: true,
                        fast_not_enabled: false,
                    },
                    details: [
                        caps("two", [Supported, Unsupported, Supported, Unsupported]),
                        caps("three", [Supported, Supported, Supported, Supported]),
                    ]
                    .into_iter()
                    .map(|caps| (caps.id.clone(), caps))
                    .collect(),
                },
                ProfileSummary {
                    name: "plain".into(),
                    provider_type: ProviderKind::Anthropic,
                    models: vec!["solo".into()],
                    default_model: Some("solo".into()),
                    effort_levels: [("solo".to_owned(), vec!["low".to_owned(), "high".to_owned()])]
                        .into(),
                    attributes: AttributeReach::default(),
                    details: BTreeMap::new(),
                },
            ]
        }

        fn screen() -> egui_kittest::Harness<'static, Picker> {
            let mut harness = egui_kittest::Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(900.0, 700.0))
                .build_ui_state(
                    |ui, picker: &mut Picker| {
                        crate::theme::install(ui.ctx());
                        let profiles = picker.profiles.clone();
                        let chosen = model_picker_with(
                            ui,
                            ModelPickerContext {
                                profiles: &profiles,
                                preference: picker.current.as_ref(),
                                default_model: None,
                                enabled: true,
                                suggest_effort: false,
                            },
                            &mut picker.state,
                            ButtonStyle::default(),
                        );
                        if let Some(chosen) = chosen {
                            picker.current.clone_from(&chosen);
                            picker.chosen.push(chosen);
                        }
                    },
                    Picker {
                        profiles: profiles(),
                        current: None,
                        state: ModelPickerState::default(),
                        chosen: vec![],
                    },
                );
            harness.run_steps(2);
            harness
        }

        /// Opens the picker and picks the `n`th model row (0 is Automatic) with the keyboard.
        fn pick(harness: &mut egui_kittest::Harness<'static, Picker>, n: usize) {
            let button = harness
                .query_by_label("Select model")
                .map(|_| "Select model".to_owned())
                .unwrap_or_else(|| {
                    let current = harness.state().current.clone().expect("a model");
                    selection_label(&current, &harness.state().profiles)
                });
            harness.get_by_label(&button).click();
            harness.run_steps(3);
            for _ in 0..n {
                harness.key_press(Key::ArrowDown);
                harness.run_steps(1);
            }
            harness.key_press(Key::Enter);
            harness.run_steps(3);
        }

        /// Saves what is drawn when `EVORCH_GUI_CAPTURE_DIR` names a directory (for review).
        fn capture(harness: &mut egui_kittest::Harness<'static, Picker>, name: &str) {
            if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR") {
                let path = std::path::Path::new(&dir).join(format!("{name}.png"));
                harness.render().unwrap().save(path).unwrap();
            }
        }

        fn switch_on(harness: &egui_kittest::Harness<'static, Picker>, label: &str) -> bool {
            harness
                .get_by_role_and_label(Role::CheckBox, label)
                .accesskit_node()
                .toggled()
                == Some(egui::accesskit::Toggled::True)
        }

        // Given: a model with two speeds, two Daybreak programs and two efforts
        // When: it is picked, Fast and Blue are switched on and Apply is pressed
        // Then: the options are an effort slider (with Default) and two switches; nothing is
        //       chosen until Apply, which chooses all of them at once
        #[test]
        fn two_choices_are_switches_and_apply_takes_them_together() {
            let mut harness = screen();
            pick(&mut harness, 1);
            harness.get_by_label(OPTIONS_HEADING);
            harness.get_by_role_and_label(Role::Slider, EFFORT_HEADING);
            harness.get_by_label("Default:");
            assert!(
                harness
                    .query_by_role_and_label(Role::Slider, SPEED_LABEL)
                    .is_none()
            );
            assert!(!switch_on(&harness, "Fast"));
            harness
                .get_by_role_and_label(Role::CheckBox, "Fast")
                .click();
            harness.run_steps(2);
            harness
                .get_by_role_and_label(Role::CheckBox, "Daybreak Blue")
                .click();
            harness.run_steps(2);
            assert!(switch_on(&harness, "Fast") && switch_on(&harness, "Daybreak Blue"));
            assert!(harness.state().chosen.is_empty(), "nothing before Apply");
            capture(&mut harness, "model_picker_two_choices");
            harness.get_by_label(APPLY_LABEL).click();
            harness.run_steps(3);
            let chosen = harness.state().chosen.clone();
            let [Some(chosen)] = chosen.as_slice() else {
                panic!("one explicit choice: {chosen:?}")
            };
            assert_eq!(
                (
                    chosen.model.as_deref(),
                    chosen.speed,
                    chosen.daybreak,
                    chosen.reasoning_effort.as_deref()
                ),
                (Some("two"), ModelSpeed::Fast, DaybreakAccess::Blue, None)
            );
            // The button names the display name and the options; the hover the profile and ID.
            harness.get_by_label("Model two · Fast · Daybreak Blue");
        }

        // Given: a model with three speeds and three Daybreak programs
        // When: it is picked and the speed moved to its end with the keyboard, then Esc pressed
        // Then: each is a slider named by the value chosen; Esc goes back to the list and
        //       chooses nothing, and picking it again starts from what was chosen before
        #[test]
        fn three_choices_are_sliders_and_esc_chooses_nothing() {
            let mut harness = screen();
            pick(&mut harness, 2);
            harness.get_by_role_and_label(Role::Slider, SPEED_LABEL);
            harness.get_by_role_and_label(Role::Slider, DAYBREAK_LABEL);
            assert!(
                harness
                    .query_by_role_and_label(Role::Slider, EFFORT_HEADING)
                    .is_none()
            );
            harness.get_by_label("Standard:");
            harness.key_press(Key::ArrowRight);
            harness.run_steps(1);
            harness.key_press(Key::ArrowRight);
            harness.run_steps(2);
            harness.get_by_label("Ultrafast:");
            capture(&mut harness, "model_picker_three_choices");
            harness.key_press(Key::Escape);
            harness.run_steps(3);
            harness.get_by_label(SEARCH_LABEL);
            assert!(harness.state().chosen.is_empty());
            harness.key_press(Key::Escape);
            harness.run_steps(3);
            assert!(harness.state().chosen.is_empty());
            assert!(!harness.state().state.open);

            pick(&mut harness, 2);
            harness.get_by_label("Standard:");
            harness.key_press(Key::Enter);
            harness.run_steps(3);
            assert_eq!(harness.state().chosen.len(), 1);
            assert_eq!(
                harness.state().chosen[0]
                    .as_ref()
                    .map(|chosen| chosen.speed),
                Some(ModelSpeed::Standard)
            );
        }

        // Given: a profile that sends neither speeds nor Daybreak
        // When: its model is picked
        // Then: only the effort is offered
        #[test]
        fn axes_without_a_choice_are_hidden() {
            let mut harness = screen();
            pick(&mut harness, 3);
            harness.get_by_role_and_label(Role::Slider, EFFORT_HEADING);
            assert!(
                harness
                    .query_by_role_and_label(Role::CheckBox, "Fast")
                    .is_none()
            );
            assert!(
                harness
                    .query_by_role_and_label(Role::Slider, SPEED_LABEL)
                    .is_none()
            );
            assert!(harness.query_by_label_contains("Daybreak").is_none());
        }
    }
}
