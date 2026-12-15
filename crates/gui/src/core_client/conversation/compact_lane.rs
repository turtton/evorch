//! The one-column lane's disclosures. Viewport changes can clip or scroll the
//! expanded content, but only a tap changes what is expanded.
use egui::{Align, Id, Layout, Rect, Response, RichText, Sense, Ui, UiBuilder, vec2};
use workbench_protocol::commands::ObservedStop;
use workbench_protocol::ids::ThreadId;

pub(super) mod budget;

use super::{Activity, StatusUsage, StopChat, stop_action, thread_phase, wall_text};
use crate::core_client::cache::Cache;
use crate::core_client::features::lanes::LaneCardView;
use crate::core_client::shell::Effect;
use crate::panes::phase_indicator::phase_circle;
use crate::theme::widgets::{accessible, badge, ghost, icon_text};
use crate::theme::{icons, text::muted, tokens::*};
use workbench_protocol::ids::RunId;

#[derive(Default, Clone, Copy)]
pub(super) struct Open {
    pub header: bool,
    pub questions: bool,
    pub status: bool,
}

impl Open {
    pub fn load(ui: &Ui, id: Id) -> Self {
        ui.data(|data| data.get_temp(id)).unwrap_or_default()
    }

    pub fn store(self, ui: &Ui, id: Id) {
        ui.data_mut(|data| data.insert_temp(id, self));
    }
}

pub(super) fn enabled(ui: &Ui, cache: &Cache, thread: &ThreadId) -> bool {
    crate::core_client::web_shell::compact(ui.ctx())
        && cache
            .threads
            .get(thread.as_str())
            .is_some_and(|view| view.lane)
}

/// A single touch target with passive chips. An adjacent action (such as Stop)
/// is its own target, so it cannot also toggle the disclosure.
pub(in crate::core_client) fn disclosure(
    ui: &mut Ui,
    label: &str,
    open: bool,
    contents: impl FnOnce(&mut Ui),
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), TOUCH_TARGET), Sense::click());
    let visuals = ui.style().interact(&response);
    ui.painter()
        .rect_filled(rect, visuals.corner_radius, palette().SURFACE_RAISED);
    let mut row = ui.new_child(
        UiBuilder::new()
            .max_rect(rect.shrink2(vec2(SP_2, 0.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
    row.set_clip_rect(ui.clip_rect().intersect(rect));
    // Labels and chips must not take the tap from their enclosing button.
    row.style_mut().interaction.selectable_labels = false;
    row.spacing_mut().item_spacing.x = SP_1;
    row.label(icon_text(if open {
        icons::CARET_UP
    } else {
        icons::CARET_DOWN
    }));
    contents(&mut row);
    accessible(&response, label);
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_expanded(open));
    if !response.clicked() {
        return false;
    }
    // Resizing the standalone panel can discard the pass. The same click must
    // not toggle it again when egui lays out the new height in that frame.
    let frame = ui.ctx().cumulative_frame_nr();
    ui.data_mut(|data| {
        let key = response.id.with("last-toggle");
        if data.get_temp::<u64>(key) == Some(frame) {
            return false;
        }
        data.insert_temp(key, frame);
        true
    })
}

pub(in crate::core_client) fn warning_chip(ui: &mut Ui, label: &str, meaning: &str) {
    let p = palette();
    badge(ui, label, p.WARNING_FG, p.WARNING_SURFACE).on_hover_text(meaning);
}

pub(super) fn stop_label(stop: &StopChat) -> &'static str {
    match stop.expected {
        ObservedStop::RootOnly => "Stop",
        _ => "Stop agents",
    }
}

pub(super) fn action_width(ui: &Ui, label: &str) -> f32 {
    let text = egui::WidgetText::from(label).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Button,
    );
    (text.size().x + 2.0 * ui.spacing().button_padding.x).max(TOUCH_TARGET)
}

pub(super) fn stop(ui: &mut Ui, stop: Option<&StopChat>, enabled: bool, effects: &mut Vec<Effect>) {
    if let Some(stop) = stop {
        let button = egui::Button::new(RichText::new(stop_label(stop)).color(palette().ERROR_FG))
            .fill(palette().ERROR_SURFACE)
            .min_size(egui::Vec2::splat(TOUCH_TARGET));
        let key = Id::unique(("compact-lane-stop", &stop.thread));
        let frame = ui.ctx().cumulative_frame_nr();
        if ui.add_enabled(enabled, button).clicked()
            && ui.data_mut(|data| {
                if data.get_temp::<u64>(key) == Some(frame) {
                    return false;
                }
                data.insert_temp(key, frame);
                true
            })
        {
            effects.push(Effect::send(stop_action(stop)));
        }
    }
}

pub(super) fn lane_summary(
    ui: &mut Ui,
    card: Option<&LaneCardView<'_>>,
    phase: Option<ThreadRunPhase>,
    stalled: bool,
    open: &mut bool,
    trailing: impl FnOnce(&mut Ui),
) {
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), TOUCH_TARGET),
        Layout::right_to_left(Align::Center),
        |ui| {
            trailing(ui);
            let label = if *open {
                "Hide lane details"
            } else {
                "Show lane details"
            };
            if disclosure(ui, label, *open, |ui| {
                phase_circle(ui, phase);
                let marks = card.map(LaneCardView::compact_marks).unwrap_or_default();
                let needs_you = marks.needs_you
                    || matches!(
                        phase,
                        Some(ThreadRunPhase::Question | ThreadRunPhase::Approval)
                    );
                if needs_you {
                    warning_chip(ui, "Needs you", "The lane needs your attention");
                }
                if marks.attention {
                    warning_chip(ui, "Attention", "The lane has entries that need attention");
                }
                if marks.held {
                    warning_chip(ui, "Held", "Notices to the lead are held");
                }
                if stalled {
                    warning_chip(ui, "Stalled", "Lane delivery is stalled");
                }
                let title = if needs_you && phase == Some(ThreadRunPhase::Question) {
                    "Lane".into()
                } else {
                    format!("Lane · {}", phase.map_or("New", phase_label))
                };
                ui.add(egui::Label::new(title).truncate().selectable(false));
            }) {
                *open = !*open;
            }
        },
    );
}

pub(super) fn status(
    ui: &mut Ui,
    cache: &Cache,
    thread: &ThreadId,
    root: Option<&RunId>,
    activity: Activity,
    shown: StatusUsage<'_>,
    (room, open): (f32, &mut bool),
) {
    if room < TOUCH_TARGET {
        return;
    }
    let phase = thread_phase(cache, thread, root, activity);
    let wall = wall_text(shown.wall.as_ref(), shown.now);
    let label = if *open {
        "Hide status details"
    } else {
        "Show status details"
    };
    if disclosure(ui, label, *open, |ui| {
        phase_circle(ui, phase);
        ui.label(muted(phase.map_or("New", phase_label)));
        ui.label(muted(&wall));
    }) {
        *open = !*open;
    }
    let line = TOUCH_TARGET;
    if *open && room >= TOUCH_TARGET + ui.spacing().item_spacing.y + line {
        let current = super::current_root(cache, thread, root).filter(|run| &run.thread == thread);
        egui::ScrollArea::horizontal()
            .id_salt("compact-lane-status")
            .max_height(line)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.set_min_height(line);
                    super::status_metrics(ui, cache, thread, root, current, &shown);
                    crate::core_client::idle_countdown::show(
                        ui,
                        current.and_then(|run| run.idle_compact_due_at),
                    );
                });
            });
    }
    if shown.wall.is_some_and(|wall| wall.running()) {
        ui.ctx().request_repaint_after(super::WALL_REPAINT);
    }
}

pub(super) fn control(ui: &mut Ui, icon: &str, label: &str) -> Response {
    let response = ui.add(ghost(icon_text(icon)).min_size(vec2(TOUCH_TARGET, TOUCH_TARGET)));
    accessible(&response, label);
    response.on_hover_text(label)
}

pub(super) fn editor_slot(ui: &mut Ui, height: f32) -> Rect {
    ui.allocate_space(vec2(ui.available_width(), height)).1
}

/// The visual viewport shrinks while the layout viewport stays put. A pinch
/// zoom also makes it smaller, but does not take away a row of the editor.
pub(super) fn keyboard_visible() -> bool {
    #[cfg(target_arch = "wasm32")]
    if let Some(window) = web_sys::window()
        && let Some(layout) = window.inner_height().ok().and_then(|value| value.as_f64())
        && let Some(visual) = window.visual_viewport()
    {
        return (visual.scale() - 1.0).abs() < 0.01 && layout - visual.height() >= 100.0;
    }
    false
}
