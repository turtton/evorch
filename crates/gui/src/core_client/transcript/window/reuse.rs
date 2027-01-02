use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use egui::{Id, Rangef, Style, Ui};

use super::{ViewAnchor, Visit, WindowInputs};
use crate::{
    core_client::{
        cache::{Cache, Revision, RowRevisions, RunGeneration},
        transcript::Scope,
    },
    panes::markdown_render::layout_observations::Observations,
};
use workbench_protocol::views::{CommittedMessage, MessageContent, MessageRole};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::core_client::transcript) struct Version {
    row: Revision,
    body: Option<Revision>,
}

impl Version {
    pub(in crate::core_client::transcript) fn of(
        cache: &Cache,
        rows: Option<&RowRevisions>,
        message: &CommittedMessage,
    ) -> Option<Self> {
        if message.presentation.is_some()
            || !matches!(message.role, MessageRole::User | MessageRole::Assistant)
        {
            return None;
        }
        Some(Self {
            row: rows?.get(message)?,
            body: match &message.content {
                MessageContent::Inline { .. } => None,
                MessageContent::Body(body) => {
                    if !cache.bodies.contains_key(body.body_id.as_str()) {
                        return None;
                    }
                    Some(cache.body_revision(body.body_id.as_str())?)
                }
            },
        })
    }
}

#[derive(Clone, Default)]
struct Windows(HashMap<Id, Window>);

#[derive(Clone)]
struct Window {
    frame: u64,
    run: Option<(RunGeneration, Weak<()>)>,
    environment: Environment,
    entries: HashMap<Id, Entry>,
}

fn windows_id(ctx: &egui::Context) -> Id {
    Id::unique("evorch.transcript.windows").with(ctx.viewport_id())
}

fn install_sweep(ctx: &egui::Context) {
    let installed = Id::unique("evorch.transcript.window-sweep-installed");
    let register = ctx.data_mut(|data| {
        if data.get_temp::<bool>(installed).is_some() {
            return false;
        }
        data.insert_temp(installed, true);
        true
    });
    if register {
        ctx.on_end_pass(
            "evorch.transcript.window-sweep",
            Arc::new(|ctx| {
                let id = windows_id(ctx);
                let frame = ctx.cumulative_frame_nr();
                ctx.data_mut(|data| {
                    data.get_temp_mut_or_default::<Windows>(id)
                        .0
                        .retain(|_, window| {
                            frame.saturating_sub(window.frame) <= 4
                                && window
                                    .run
                                    .as_ref()
                                    .is_none_or(|(_, lease)| lease.strong_count() > 0)
                        });
                });
            }),
        );
    }
}

/// Find temporarily draws everything, but must not replace or expire its
/// unmarked measurements simply because a search stays open for many frames.
pub(super) fn keep_alive(ui: &Ui, id: Id) {
    let context_id = windows_id(ui.ctx());
    let frame = ui.ctx().cumulative_frame_nr();
    ui.data_mut(|data| {
        if let Some(window) = data
            .get_temp_mut_or_default::<Windows>(context_id)
            .0
            .get_mut(&id)
        {
            window.frame = frame;
        }
    });
}

#[derive(Clone, PartialEq)]
struct Environment {
    style: Arc<Style>,
    fonts: u64,
    ppp: u32,
    coarse: bool,
    enabled: bool,
    threads: u64,
}

impl Environment {
    fn same(&self, previous: &Self) -> bool {
        self.fonts == previous.fonts
            && self.ppp == previous.ppp
            && self.coarse == previous.coarse
            && self.enabled == previous.enabled
            && self.threads == previous.threads
            && (Arc::ptr_eq(&self.style, &previous.style) || self.style == previous.style)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Bounds {
    width: u32,
    remaining: u32,
    x: [u32; 4],
}

impl Bounds {
    fn of(ui: &Ui, coarse: bool) -> Self {
        let min = ui.min_rect();
        let max = ui.max_rect();
        Self {
            width: ui.available_width().to_bits(),
            remaining: if coarse {
                ui.available_rect_before_wrap().height().to_bits()
            } else {
                0
            },
            x: [
                min.left().to_bits(),
                min.right().to_bits(),
                max.left().to_bits(),
                max.right().to_bits(),
            ],
        }
    }
}

/// Coordinates in the same signed binade have the same f32 granularity.
/// Layout positions are rounded to multiples of 1/32pt, but an intermediate
/// sum right around that rounding boundary is sensitive to both sign and ULP.
/// In particular a measured span must not straddle zero or a precision change.
fn band(top: f32, height: f32) -> Option<u32> {
    let band_of = |y: f32| y.to_bits() & 0xff80_0000;
    let bottom = top + height;
    // Leave room for the frames and the rounding of the last widget. Refuse
    // very large coordinates where even two successive UI-grid points do not
    // have the same significand parity.
    let first = band_of(top - 1.0);
    (height >= 0.0
        && top.abs().max(bottom.abs()) < 262_144.0
        && first == band_of(bottom + 1.0)
        && (top * 32.0).fract() == 0.0)
        .then_some(first)
}

#[derive(Clone)]
struct Entry {
    version: Version,
    bounds: Bounds,
    /// Where the row started when it was measured.
    #[cfg(any(test, feature = "transcript-bench"))]
    top: f32,
    height: f32,
    band: Option<u32>,
    visits: Visit,
    warm: bool,
    seen: u64,
    skipped: bool,
    blocked: bool,
    clipped_code: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::core_client) struct Metrics {
    pub skipped: usize,
    pub inside: usize,
    pub unknown_outside: usize,
    pub horizontal_scroll: usize,
    pub clipped_code: usize,
    pub tables: usize,
    pub images: usize,
    pub horizontal_growth: usize,
    pub coordinate_miss: usize,
    pub touch_height_miss: usize,
    pub key_miss: usize,
    pub overwrites: usize,
    pub over_one_pixel: usize,
    pub cold: bool,
    pub environment_changed: bool,
    #[cfg(any(test, feature = "transcript-bench"))]
    pub top_same: usize,
    #[cfg(any(test, feature = "transcript-bench"))]
    pub band_same: usize,
    #[cfg(any(test, feature = "transcript-bench"))]
    pub neither: usize,
}

fn metrics_id(ctx: &egui::Context) -> Id {
    Id::unique("evorch.transcript.window-metrics").with(ctx.viewport_id())
}

#[cfg(test)]
pub(in crate::core_client) fn metrics(ctx: &egui::Context) -> Metrics {
    let id = metrics_id(ctx);
    ctx.data(|data| data.get_temp(id).unwrap_or_default())
}

#[cfg(test)]
pub(super) fn retained_entries(ctx: &egui::Context) -> usize {
    let id = windows_id(ctx);
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<Windows>(id)
            .0
            .values()
            .map(|window| window.entries.len())
            .sum()
    })
}

pub(super) enum Row {
    Skip {
        #[cfg(test)]
        top: f32,
        #[cfg(test)]
        height: f32,
    },
    Measure(Recording),
}

pub(super) struct Recording {
    id: Id,
    top: f32,
    version: Version,
    bounds: Bounds,
    observations: Observations,
}

pub(super) struct Pass {
    id: Id,
    context_id: Id,
    window: Window,
    visible: Rangef,
    overscan: f32,
    seen: u64,
    pending: f32,
    metrics: Metrics,
    /// A known height in an otherwise unchanged context was different as it entered the window.
    pub relaid: bool,
}

impl Pass {
    pub fn start(ui: &Ui, inputs: WindowInputs<'_>) -> Option<Self> {
        use std::hash::{Hash, Hasher};
        let WindowInputs {
            transcript_id: id,
            cache,
            scope,
            visible,
            workspace,
            ..
        } = inputs;
        let run = match scope {
            Scope::Thread(_) => None,
            Scope::Run { run, .. } => Some(cache.run_layout_lease(run.as_str())?),
        };
        let context_id = windows_id(ui.ctx());
        install_sweep(ui.ctx());
        let frame = ui.ctx().cumulative_frame_nr();
        let make_environment = || {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            workspace.hash(&mut hasher);
            for thread in cache.threads.keys() {
                thread.hash(&mut hasher);
            }
            Environment {
                style: Arc::clone(ui.style()),
                fonts: crate::theme::fonts::generation(ui.ctx()),
                ppp: ui.pixels_per_point().to_bits(),
                coarse: crate::core_client::web_shell::coarse_pointer(ui.ctx()),
                enabled: ui.is_enabled(),
                threads: hasher.finish(),
            }
        };
        let environment = make_environment();
        let previous = ui.data_mut(|data| {
            let windows = data.get_temp_mut_or_default::<Windows>(context_id);
            windows.0.remove(&id)
        });
        let cold = previous.is_none();
        let environment_changed = previous
            .as_ref()
            .is_some_and(|w| !w.environment.same(&environment));
        let mut window = previous
            .filter(|w| {
                let generation = |run: &Option<(RunGeneration, Weak<()>)>| {
                    run.as_ref().map(|(generation, _)| *generation)
                };
                generation(&w.run) == generation(&run) && !environment_changed
            })
            .unwrap_or(Window {
                frame,
                run,
                environment,
                entries: HashMap::new(),
            });
        window.frame = frame;
        Some(Self {
            id,
            context_id,
            window,
            overscan: visible.span().max(400.0),
            visible,
            seen: ui.ctx().cumulative_pass_nr(),
            pending: 0.0,
            metrics: Metrics {
                cold,
                environment_changed,
                ..Metrics::default()
            },
            relaid: false,
        })
    }

    pub fn row(&mut self, ui: &mut Ui, id: Id, version: Version, view: &mut ViewAnchor) -> Row {
        let coarse = self.window.environment.coarse;
        // When the remaining height can change a touch target's position we
        // take the key from the real placer, not a predicted remaining height.
        if coarse && ui.available_rect_before_wrap().height() != 0.0 {
            self.flush(ui);
        }
        let top = ui.cursor().min.y + self.pending;
        let bounds = Bounds::of(ui, coarse);
        if let Some(entry) = self.window.entries.get_mut(&id) {
            let coordinate = entry
                .band
                .is_some_and(|b| band(top, entry.height) == Some(b));
            if !coordinate {
                self.metrics.coordinate_miss += 1;
            }
            if entry.bounds.remaining != bounds.remaining {
                self.metrics.touch_height_miss += 1;
            }
            if entry.version != version || entry.bounds != bounds {
                self.metrics.key_miss += 1;
            }
            // Measurement only: how a row that could be reused by height stands against
            // the place it was measured at.
            #[cfg(any(test, feature = "transcript-bench"))]
            if entry.warm
                && !entry.blocked
                && entry.version == version
                && entry.bounds == bounds
                && (top > self.visible.max + self.overscan
                    || top + entry.height < self.visible.min - self.overscan)
            {
                if top == entry.top {
                    self.metrics.top_same += 1;
                } else if coordinate {
                    self.metrics.band_same += 1;
                } else {
                    self.metrics.neither += 1;
                }
            }
            if entry.warm
                && !entry.blocked
                && entry.version == version
                && entry.bounds == bounds
                && coordinate
                && (top > self.visible.max + self.overscan
                    || top + entry.height < self.visible.min - self.overscan)
            {
                self.metrics.skipped += 1;
                entry.skipped = true;
                entry.seen = self.seen;
                let visit = &entry.visits;
                view.observe(
                    &visit.key,
                    &visit.replaced,
                    top + visit.top,
                    top + visit.bottom,
                    visit.chosen,
                );
                self.pending += entry.height;
                return Row::Skip {
                    #[cfg(test)]
                    top,
                    #[cfg(test)]
                    height: entry.height,
                };
            }
        }
        self.flush(ui);
        Row::Measure(Recording {
            id,
            top: ui.cursor().min.y,
            version,
            bounds: Bounds::of(ui, coarse),
            observations: Observations::read(ui.ctx()),
        })
    }

    pub fn flush(&mut self, ui: &mut Ui) {
        if self.pending > 0.0 {
            ui.add_space(std::mem::take(&mut self.pending));
        }
    }

    pub fn record(&mut self, ui: &Ui, before: Recording, visit: Visit) {
        let height = ui.cursor().min.y - before.top;
        let band = band(before.top, height);
        self.laid_out(before.top, height);
        let same = |entry: &Entry| {
            entry.version == before.version && entry.bounds == before.bounds && entry.band == band
        };
        let observed = Observations::read(ui.ctx());
        let horizontal = before.observations.horizontal_scroll != observed.horizontal_scroll;
        let clipped_code = before.observations.clipped_code != observed.clipped_code;
        let table = before.observations.tables != observed.tables;
        let image = before.observations.images != observed.images;
        let growth = before.bounds.x != Bounds::of(ui, self.window.environment.coarse).x;
        self.metrics.horizontal_scroll += usize::from(horizontal);
        self.metrics.clipped_code += usize::from(clipped_code);
        self.metrics.tables += usize::from(table);
        self.metrics.images += usize::from(image);
        self.metrics.horizontal_growth += usize::from(growth);
        let blocked = horizontal || table || image || growth;
        let warm = !blocked
            && self.window.entries.get(&before.id).is_some_and(|entry| {
                same(entry)
                        && !entry.blocked
                        && entry.clipped_code == clipped_code
                        // Even a floating bar can change the reserved height
                        // on the pass after discovering it is needed.
                        && (!clipped_code || entry.height == height)
            });
        if let Some(entry) = self.window.entries.get(&before.id)
            && entry.skipped
            && same(entry)
            && entry.height != height
        {
            self.relaid = true;
            self.metrics.overwrites += 1;
            if (entry.height - height).abs() * ui.pixels_per_point() > 1.0 {
                self.metrics.over_one_pixel += 1;
                tracing::debug!(
                    id = ?before.id,
                    previous = entry.height,
                    actual = height,
                    "transcript row differed from its measurement by more than one pixel"
                );
            }
        }
        self.window.entries.insert(
            before.id,
            Entry {
                version: before.version,
                bounds: before.bounds,
                #[cfg(any(test, feature = "transcript-bench"))]
                top: before.top,
                height,
                band,
                visits: visit,
                warm,
                seen: self.seen,
                skipped: false,
                blocked,
                clipped_code,
            },
        );
    }

    pub fn laid_out(&mut self, top: f32, height: f32) {
        if top > self.visible.max + self.overscan || top + height < self.visible.min - self.overscan
        {
            self.metrics.unknown_outside += 1;
        } else {
            self.metrics.inside += 1;
        }
    }

    pub fn store(mut self, ui: &Ui) {
        debug_assert_eq!(self.pending, 0.0);
        self.window
            .entries
            .retain(|_, entry| entry.seen == self.seen);
        #[cfg(any(test, feature = "transcript-bench"))]
        super::totals::add_window_pass(ui.ctx(), &self.metrics);
        let metrics_id = metrics_id(ui.ctx());
        ui.data_mut(|data| {
            data.get_temp_mut_or_default::<Windows>(self.context_id)
                .0
                .insert(self.id, self.window);
            data.insert_temp(metrics_id, self.metrics);
        });
        tracing::trace!(
            skipped = self.metrics.skipped,
            inside = self.metrics.inside,
            unknown_outside = self.metrics.unknown_outside,
            cold = self.metrics.cold,
            environment_changed = self.metrics.environment_changed,
            "transcript layout work"
        );
    }

    #[cfg(test)]
    pub(super) fn replayed(&self, id: Id) -> Visit {
        self.window.entries[&id].visits.clone()
    }
}
