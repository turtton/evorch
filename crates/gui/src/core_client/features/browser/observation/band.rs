//! What the panes of the Subagents tab ask of the observation, and what they read from it.
//!
//! The observation stays one: one watched run, whichever surface shows it. A pane only
//! says that it is drawn showing a run's page ([`ObservationFeature::band_watch`]) and
//! that the tab is on screen at all ([`ObservationFeature::band_begin`], which keeps the
//! list of runs known), and the next `maintain` of the Browser feature turns that into
//! the same subscribe, bind and release it does for its own tab. A pane does not choose
//! what is watched: only the person's Browser button or Observe this run does
//! ([`ObservationFeature::band_observe`]), and a pane scrolled away or switched to
//! another mode lets the watch go without another pane taking it over.
use std::{collections::BTreeSet, time::Duration};

use egui::TextureHandle;
use workbench_protocol::{ids::RunId, namespaces::browser::observation::ObservationTarget};

use super::{Cross, FeatureContext, ObservationFeature, Runs};

/// What was asked for since the last `maintain`.
#[derive(Default)]
pub(super) struct Demand {
    discover: bool,
    watch: BTreeSet<RunId>,
}

impl Demand {
    pub(super) fn watches(&self, run: &RunId) -> bool {
        self.watch.contains(run)
    }

    pub(super) fn discovers(&self) -> bool {
        self.discover || !self.watch.is_empty()
    }
}

/// Whether a run's page can be shown in a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// The list of runs is not known (not asked yet, or being read again, or it failed).
    Unknown,
    /// The core lists no page of the run, or its page has no tab.
    Unavailable,
    Available,
}

/// What a pane knows of the page of a run of a lane thread, which is read only once the
/// person chose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanePage<'a> {
    /// Not chosen, or to be read again: the person may choose it.
    Unasked,
    /// The core is being asked whether the run has a page.
    Checking,
    Present,
    /// The core answered: the run has no page.
    Absent,
    /// The core could not say.
    Failed(&'a str),
}

/// What a pane shows of a run's page.
pub struct PaneView<'a> {
    pub texture: Option<&'a TextureHandle>,
    /// The picture is the live watch of this run, not a still one.
    pub live: bool,
    /// This run is the one being watched and its first frame has not come yet.
    pub waiting: bool,
    /// How long ago the still picture was taken in; none for a live one or no picture.
    pub age: Option<Duration>,
    /// Why the watch of this run ended and is not started again by itself.
    pub note: Option<&'a str>,
}

impl ObservationFeature {
    /// The Subagents tab is on screen with panes: the list of runs is kept and read again on
    /// its period, and a frame already bound is taken in. Nothing is subscribed by this.
    pub fn band_begin(&mut self, ctx: &mut FeatureContext<'_>, egui_ctx: &egui::Context) {
        self.band_discover();
        self.lead = ctx.selection().thread.clone();
        self.ingest(ctx, egui_ctx);
        if let Some(wait) = self.relist_in(self.clock.now()) {
            egui_ctx.request_repaint_after(wait);
        }
    }

    /// The list of runs is kept and read again on its period at the next `maintain`, with no
    /// pane drawn and nothing subscribed (the View pane's Preview asks for it so that it can
    /// say an agent has a page open).
    pub fn band_discover(&mut self) {
        self.band.discover = true;
    }

    /// The panes drawn this frame that show the page of their run.
    pub fn band_watch(&mut self, runs: impl IntoIterator<Item = RunId>) {
        self.band.watch.extend(runs);
    }

    /// The person chose to watch this run, from a pane. A run of another thread than the tab's
    /// (a lane's) is watched where it is: the selection stays, and the one watch moves to it.
    pub fn band_observe(&mut self, target: ObservationTarget) {
        let cross = self
            .lead
            .as_ref()
            .is_some_and(|lead| *lead != target.thread);
        self.choose(target, cross);
    }

    /// What is known of the page of `run`, a run of another thread than the tab's that a
    /// pane may show, apart from the live watch of it.
    pub fn band_lane_page(&self, run: &RunId) -> LanePage<'_> {
        if !self.target_cross || !self.band_is_target(run) {
            return LanePage::Unasked;
        }
        match &self.cross {
            Cross::Unknown => LanePage::Unasked,
            Cross::Loading => LanePage::Checking,
            Cross::Found(_) => LanePage::Present,
            Cross::Absent => LanePage::Absent,
            Cross::Failed(message) => LanePage::Failed(message),
        }
    }

    pub fn band_availability(&self, run: &RunId) -> Availability {
        let Runs::Loaded(scopes) = &self.runs else {
            return Availability::Unknown;
        };
        if !scopes.iter().any(|scope| &scope.run == run) {
            return Availability::Unavailable;
        }
        let known = self
            .live
            .as_ref()
            .filter(|live| &live.scope.run == run)
            .map(|live| live.snapshot.as_ref())
            .or_else(|| {
                self.stopped
                    .iter()
                    .find(|stopped| &stopped.scope.run == run)
                    .map(|stopped| stopped.snapshot.as_ref())
            })
            .flatten();
        if known.is_some_and(|snapshot| snapshot.tabs.is_empty()) {
            Availability::Unavailable
        } else {
            Availability::Available
        }
    }

    /// The watch of `run` is the one on screen elsewhere too (the last chosen).
    pub fn band_is_target(&self, run: &RunId) -> bool {
        self.target
            .as_ref()
            .is_some_and(|target| &target.run == run)
    }

    pub fn band_view(&self, run: &RunId) -> PaneView<'_> {
        let is_target = self.band_is_target(run);
        let live = self.live.as_ref().filter(|live| &live.scope.run == run);
        let stopped = self
            .stopped
            .iter()
            .find(|stopped| &stopped.scope.run == run);
        let note = self
            .hold
            .as_ref()
            .filter(|hold| &hold.target.run == run)
            .map(|hold| hold.message.as_str());
        let age = |at| self.clock.now().saturating_duration_since(at);
        if let Some(shown) = live.and_then(|live| live.shown.as_ref()) {
            return PaneView {
                texture: shown.picture.texture(),
                live: true,
                waiting: false,
                age: None,
                note,
            };
        }
        let still = stopped.map(|stopped| &stopped.shown);
        PaneView {
            texture: still.and_then(|shown| shown.picture.texture()),
            live: false,
            waiting: is_target && note.is_none(),
            age: still.map(|shown| age(shown.at)),
            note,
        }
    }
}
