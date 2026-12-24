//! The View pane's mode: what its area shows, the artifacts a person opened (Preview) or what
//! the agents' browsers show (Agent browser). Only the chosen one is drawn, and both fill what
//! is left of the pane.
//!
//! The row of choices looks like the Subagents tab's modes: buttons, or one menu where the
//! pane is too narrow for them. A dot beside Agent browser says an agent has a page open,
//! whatever is shown.
use egui::{Align2, ComboBox, Rect, Role, Sense, TextStyle, Ui, WidgetInfo, vec2};

use crate::theme::tokens::palette;

/// Narrower than this, the modes are one menu.
const MODE_MENU_BELOW: f32 = 200.0;
const DOT_SIDE: f32 = 8.0;
const AGENT_PAGE_OPEN: &str = "An agent page is open";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ViewMode {
    Preview,
    AgentBrowser,
}

impl ViewMode {
    const ALL: [Self; 2] = [Self::Preview, Self::AgentBrowser];

    fn label(self) -> &'static str {
        match self {
            Self::Preview => "Preview",
            Self::AgentBrowser => "Agent browser",
        }
    }
}

/// The modes, the one shown marked. Returns the mode pressed, if it is another one.
pub(super) fn mode_row(ui: &mut Ui, shown: ViewMode, agent_open: bool) -> Option<ViewMode> {
    let mut picked = None;
    ui.horizontal_wrapped(|ui| {
        if ui.available_width() < MODE_MENU_BELOW {
            let response = ComboBox::from_id_salt("view-mode")
                .selected_text(shown.label())
                .width(0.0)
                .show_ui(ui, |ui| {
                    for mode in ViewMode::ALL {
                        let selected = mode == shown;
                        let item = ui.selectable_label(selected, mode.label());
                        let name = format!("Show {}", mode.label());
                        item.widget_info(|| {
                            WidgetInfo::selected(Role::Button, true, selected, &name)
                        });
                        if item.clicked() && !selected {
                            picked = Some(mode);
                            ui.close();
                        }
                    }
                });
            let name = format!("View: {}", shown.label());
            let enabled = response.response.enabled();
            response
                .response
                .widget_info(|| WidgetInfo::labeled(Role::ComboBox, enabled, &name));
            if agent_open {
                agent_dot(ui);
            }
        } else {
            for mode in ViewMode::ALL {
                let selected = mode == shown;
                let response = ui.selectable_label(selected, mode.label());
                let name = format!("Show {}", mode.label());
                response.widget_info(|| WidgetInfo::selected(Role::Button, true, selected, &name));
                if response.clicked() && !selected {
                    picked = Some(mode);
                }
                if mode == ViewMode::AgentBrowser && agent_open {
                    agent_dot(ui);
                }
            }
        }
    });
    picked
}

/// The small running-colored dot that says an agent has a page open.
fn agent_dot(ui: &mut Ui) {
    let (rect, response) = ui.allocate_exact_size(vec2(DOT_SIDE, DOT_SIDE), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, AGENT_PAGE_OPEN));
    ui.painter()
        .circle_filled(rect.center(), DOT_SIDE / 2.0, palette().RUNNING);
    response.on_hover_text(AGENT_PAGE_OPEN);
}

/// `text` alone in what is left of the pane, centered on both axes.
pub(super) fn empty_state(ui: &mut Ui, text: &str) {
    let rect: Rect = ui.available_rect_before_wrap();
    let response = ui.allocate_rect(rect, Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, text));
    let font = TextStyle::Body.resolve(ui.style());
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        font,
        palette().TEXT_MUTED,
    );
}
