//! Measurements from one complete transcript layout. They describe that pass, not
//! heights that are safe to reuse at a different scroll offset or device scale.
use std::{ops::Range, sync::Arc};

use egui::{Id, Style, Ui, UiBuilder};

use super::ViewAnchor;

#[derive(Clone)]
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "recorded for the later windowed layout")
)]
pub(super) struct Visit {
    pub key: String,
    pub replaced: Vec<String>,
    pub top: f32,
    pub bottom: f32,
    pub chosen: bool,
}

#[derive(Clone)]
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "recorded for the later windowed layout")
)]
struct Unit {
    id: Id,
    top: f32,
    height: f32,
    visits: Range<usize>,
}

/// An ordered index, replaced on each unmarked layout. No entry is used to
/// advance the cursor: text can round differently even at the same width and DPR.
#[derive(Clone, Default)]
pub(super) struct Measurements {
    units: Vec<Unit>,
    visits: Vec<Visit>,
    #[cfg(test)]
    pass: Option<tests::Pass>,
}

pub(super) struct Layout {
    key: Id,
    measurements: Option<Measurements>,
    without_spacing: Arc<Style>,
    #[cfg(test)]
    flat: Option<bool>,
}

impl Layout {
    pub fn new(ui: &Ui, base: Id, measured: bool, view: &mut ViewAnchor) -> Self {
        let key = base.with("unit-measurements");
        let mut measurements = measured
            .then(|| ui.data_mut(|data| data.remove_temp::<Measurements>(key).unwrap_or_default()));
        if let Some(measurements) = &mut measurements {
            measurements.units.clear();
            view.visits = std::mem::take(&mut measurements.visits);
            view.visits.clear();
        }
        let mut style = ui.style().as_ref().clone();
        style.spacing.item_spacing.y = 0.0;
        Self {
            key,
            measurements,
            without_spacing: Arc::new(style),
            #[cfg(test)]
            flat: ui.data(|data| data.get_temp(tests::comparison_id())),
        }
    }

    pub fn draw(
        &mut self,
        ui: &mut Ui,
        id: Id,
        view: &mut ViewAnchor,
        draw: impl FnOnce(&mut Ui, &mut ViewAnchor),
    ) {
        let without_spacing = Arc::clone(&self.without_spacing);
        self.measure(ui, id, view, |ui, view, scope| {
            if let Some(scope) = scope {
                let style = Arc::clone(ui.style());
                ui.set_style(without_spacing);
                ui.scope_builder(
                    UiBuilder::new().scope_id(scope).style(Arc::clone(&style)),
                    |ui| {
                        draw(ui, view);
                        // Include the child's trailing spacing exactly once. The
                        // allocation of the unit itself adds none in the parent.
                        ui.add_space(0.0);
                    },
                );
                ui.set_style(style);
            } else {
                draw(ui, view);
            }
        });
    }

    /// Also used when there is already a row scope to assign the stable ID to.
    pub fn measure(
        &mut self,
        ui: &mut Ui,
        id: Id,
        view: &mut ViewAnchor,
        draw: impl FnOnce(&mut Ui, &mut ViewAnchor, Option<Id>),
    ) {
        let top = ui.cursor().min.y;
        let first_visit = view.visits.len();
        view.unit_top = self.measurements.as_ref().map(|_| top);
        draw(ui, view, (!self.is_flat()).then_some(id));
        view.unit_top = None;
        if let Some(index) = &mut self.measurements {
            index.units.push(Unit {
                id,
                top,
                height: ui.cursor().min.y - top,
                visits: first_visit..view.visits.len(),
            });
        }
    }

    fn is_flat(&self) -> bool {
        #[cfg(test)]
        return self.flat == Some(true);
        #[cfg(not(test))]
        false
    }

    /// The enabled/disabled wrapper around the rows also consumes spacing before
    /// the interactive cards. That gap belongs at the end of the row sequence.
    pub fn end_rows(&mut self, ui: &Ui) {
        if let Some(last) = self
            .measurements
            .as_mut()
            .and_then(|index| index.units.last_mut())
        {
            last.height = ui.cursor().min.y - last.top;
        }
    }

    pub fn store(self, ui: &Ui, view: &mut ViewAnchor, _content_height: f32) {
        if let Some(mut index) = self.measurements {
            index.visits = std::mem::take(&mut view.visits);
            #[cfg(test)]
            if self.flat.is_some() {
                index.pass = Some(tests::Pass::new(view, _content_height));
            }
            ui.data_mut(|data| data.insert_temp(self.key, index));
        }
    }
}

#[cfg(test)]
mod tests;
