//! A pane showing the page of its run: the last picture of it, whichever pane the one
//! watch of the browser is on. The watched run's pane shows the live frames; every other
//! pane keeps the last picture it had, as a still one that says how long ago it was taken
//! and offers to watch its run instead. A pane that never had a picture, or lost it to
//! the eight stills a thread keeps, says so and offers the same.
use std::time::Duration;

use egui::{Image, Label, Ui, WidgetInfo, WidgetType};

use crate::core_client::features::browser::observation::{Availability, PaneView};
use crate::theme::text::muted;
use crate::theme::tokens::SP_1;

/// How long ago a still picture was taken, as its label says: "12s ago".
pub fn age_text(age: Duration) -> String {
    match age.as_secs() {
        s if s < 60 => format!("{s}s ago"),
        s if s < 3600 => format!("{}m ago", s / 60),
        s => format!("{}h ago", s / 3600),
    }
}

/// What a pane shows of its run's page.
pub struct Page<'a> {
    pub name: &'a str,
    pub availability: Availability,
    pub view: PaneView<'a>,
}

/// Draws the page in `ui`; returns whether Observe this run was pressed.
pub fn draw(ui: &mut Ui, page: &Page<'_>) -> bool {
    let Page {
        name,
        availability,
        view,
    } = page;
    let mut observe = false;
    let can_observe = *availability == Availability::Available;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = SP_1;
        if view.live {
            ui.add(Label::new(muted("Live")).selectable(false));
            return;
        }
        match (view.texture.is_some(), view.age) {
            (true, Some(age)) => {
                ui.add(Label::new(muted(age_text(age))).selectable(false));
                // The label counts seconds: wake for the next one while it is in view.
                let into_second = Duration::from_nanos(u64::from(age.subsec_nanos()));
                ui.ctx()
                    .request_repaint_after(Duration::from_secs(1).saturating_sub(into_second));
            }
            _ => {
                ui.add(Label::new(muted("No image")).selectable(false));
            }
        }
        if view.waiting {
            ui.add(Label::new(muted("Waiting for a frame…")).selectable(false));
            return;
        }
        let response = ui.add_enabled(can_observe, egui::Button::new("Observe this run"));
        let label = format!("Observe this run, {name}");
        response
            .widget_info(|| WidgetInfo::labeled(WidgetType::Button, can_observe, label.clone()));
        if response.clicked() {
            observe = true;
        }
    });
    if let Some(note) = view.note {
        ui.add(Label::new(muted(note)).truncate().selectable(false))
            .on_hover_text(note);
    }
    if let Some(texture) = view.texture {
        let room = ui.available_size();
        if room.x > 0.0 && room.y > 0.0 {
            let alt = if view.live {
                format!("Page of {name}")
            } else {
                format!("Last picture of the page of {name}")
            };
            ui.add(
                Image::new(texture)
                    .max_size(room)
                    .maintain_aspect_ratio(true)
                    .alt_text(alt),
            );
        }
    }
    observe
}
