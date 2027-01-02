//! Stable layout units and the window of measured rows that must be drawn.
use std::{ops::Range, sync::Arc};

use egui::{Id, Style, Ui, UiBuilder};

use super::ViewAnchor;

mod reuse;
pub(super) use reuse::Version;
#[cfg(test)]
pub(in crate::core_client) use reuse::{Metrics, metrics};
#[cfg(any(test, feature = "transcript-bench"))]
#[cfg_attr(
    not(feature = "transcript-bench"),
    allow(dead_code, reason = "most totals are read by the bench only")
)]
mod totals;
#[cfg(any(test, feature = "transcript-bench"))]
pub(in crate::core_client) use totals::take_frame_totals;
#[cfg(feature = "transcript-bench")]
pub(in crate::core_client) use totals::{FrameTotals, Kind};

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
    #[cfg(test)]
    skipped: bool,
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
    window: Option<reuse::Pass>,
    without_spacing: Arc<Style>,
    #[cfg(test)]
    flat: Option<bool>,
    #[cfg(any(test, feature = "transcript-bench"))]
    tally: totals::Tally,
}

pub(super) struct WindowInputs<'a> {
    pub transcript_id: Id,
    pub cache: &'a super::Cache,
    pub scope: super::Scope<'a>,
    pub visible: egui::Rangef,
    pub workspace: Option<&'a std::path::Path>,
    pub forced_all: bool,
}

impl Layout {
    pub fn new(ui: &Ui, base: Id, view: &mut ViewAnchor) -> Self {
        let key = base.with("unit-measurements");
        #[cfg(test)]
        let flat = ui.data(|data| data.get_temp::<bool>(tests::comparison_id()));
        #[cfg(test)]
        let measured = flat.is_some();
        #[cfg(not(test))]
        let measured = false;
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
            window: None,
            without_spacing: Arc::new(style),
            #[cfg(test)]
            flat,
            #[cfg(any(test, feature = "transcript-bench"))]
            tally: totals::Tally::default(),
        }
    }

    /// For the measurement totals: the next unit laid out shows `item`.
    #[cfg(any(test, feature = "transcript-bench"))]
    pub fn next_is(&mut self, ui: &Ui, transcript: Id, item: &super::Item<'_>) {
        self.tally.next_is(ui, transcript, item);
    }

    pub fn start_window(&mut self, ui: &Ui, inputs: WindowInputs<'_>) {
        let forced_all = inputs.forced_all;
        #[cfg(test)]
        let forced_all = forced_all
            || (self.flat.is_some()
                && !ui.data(|data| data.get_temp(tests::window_id()).unwrap_or(false)));
        if !forced_all {
            self.window = reuse::Pass::start(ui, inputs);
        } else {
            #[cfg(any(test, feature = "transcript-bench"))]
            self.tally.force();
            reuse::keep_alive(ui, inputs.transcript_id);
        }
    }

    pub fn message(
        &mut self,
        ui: &mut Ui,
        id: Id,
        version: Option<Version>,
        view: &mut ViewAnchor,
        draw: impl FnOnce(&mut Ui, &mut ViewAnchor, Option<Id>),
    ) {
        if let (Some(window), Some(version)) = (&mut self.window, version) {
            let row = window.row(ui, id, version, view);
            let reuse::Row::Measure(before) = row else {
                #[cfg(test)]
                if let Some(index) = &mut self.measurements {
                    let reuse::Row::Skip { top, height } = row else {
                        unreachable!()
                    };
                    let first = view.visits.len();
                    view.visits.push(window.replayed(id));
                    index.units.push(Unit {
                        id,
                        top,
                        height,
                        visits: first..first + 1,
                        skipped: true,
                    });
                }
                #[cfg(any(test, feature = "transcript-bench"))]
                self.tally.skipped();
                return;
            };
            #[cfg(any(test, feature = "transcript-bench"))]
            let since = web_time::Instant::now();
            if self.measurements.is_some() {
                self.measure(ui, id, view, draw);
                if let (Some(visit), Some(window)) = (view.visits.last().cloned(), &mut self.window)
                {
                    window.record(ui, before, visit);
                }
            } else {
                view.unit_top = Some(ui.cursor().min.y);
                draw(ui, view, Some(id));
                view.unit_top = None;
                let visit = view
                    .visits
                    .pop()
                    .expect("message rows always visit their anchors");
                window.record(ui, before, visit);
            }
            #[cfg(any(test, feature = "transcript-bench"))]
            self.tally.laid_out(since);
        } else {
            #[cfg(any(test, feature = "transcript-bench"))]
            let since = web_time::Instant::now();
            if let Some(window) = &mut self.window {
                window.flush(ui);
            }
            let top = ui.cursor().min.y;
            self.measure(ui, id, view, draw);
            if let Some(window) = &mut self.window {
                window.laid_out(top, ui.cursor().min.y - top);
            }
            #[cfg(any(test, feature = "transcript-bench"))]
            self.tally.laid_out(since);
        }
    }

    pub fn draw(
        &mut self,
        ui: &mut Ui,
        id: Id,
        view: &mut ViewAnchor,
        draw: impl FnOnce(&mut Ui, &mut ViewAnchor),
    ) {
        #[cfg(any(test, feature = "transcript-bench"))]
        let since = web_time::Instant::now();
        if let Some(window) = &mut self.window {
            window.flush(ui);
        }
        let top = ui.cursor().min.y;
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
        if let Some(window) = &mut self.window {
            window.laid_out(top, ui.cursor().min.y - top);
        }
        #[cfg(any(test, feature = "transcript-bench"))]
        self.tally.laid_out(since);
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
                #[cfg(test)]
                skipped: false,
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

    pub fn store(self, ui: &Ui, view: &mut ViewAnchor, _content_height: f32) -> bool {
        let mut relaid = false;
        if let Some(window) = self.window {
            relaid = window.relaid;
            window.store(ui);
        }
        #[cfg(any(test, feature = "transcript-bench"))]
        self.tally.store(ui.ctx());
        if let Some(mut index) = self.measurements {
            index.visits = std::mem::take(&mut view.visits);
            #[cfg(test)]
            if self.flat.is_some() {
                index.pass = Some(tests::Pass::new(view, _content_height));
            }
            ui.data_mut(|data| data.insert_temp(self.key, index));
        }
        relaid
    }
}

#[cfg(test)]
mod tests;
