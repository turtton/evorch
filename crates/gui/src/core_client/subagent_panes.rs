//! The Agents tab's own view of the runs it shows, in place of docking a tab of their own for
//! each: the runs that work or wait are stacked as panes under the list of runs, and the ones
//! that ended are offered in a band to read one at a time. Nothing here moves a dock tab or
//! takes the focus, whatever a run does; the tabs opened with Open pane stay as they are (see
//! [`super::run_tabs`]).
//!
//! The set comes from [`scope::resolve`]: the runs of the selected thread that have a parent,
//! however deep and whichever root they hang from, and, for a lead thread, the subagents at
//! any depth under the current root of each lane it manages as the tab's filter chooses. This
//! holds only which runs are in which group and which finished one is open: the history, the
//! pictures and the unread marks stay where they are kept.
use std::collections::{BTreeMap, BTreeSet};

use workbench_protocol::ids::{RunId, ThreadId};

use super::cache::Cache;
use super::features::evaluation::related::EvalKey;
use super::features::lanes::LaneIntent;

mod band;
mod browser_mode;
mod column;
pub mod layout;
mod modes;
pub mod scope;
mod shell_mode;
mod tab;
mod tail;

pub use scope::{Entry, ListView, Scope};
pub use tab::show;

#[derive(Default)]
pub struct SubagentPanes {
    thread: Option<ThreadId>,
    scope: Scope,
    /// The subagents that work or wait, in run id order.
    running: Vec<Entry>,
    /// The subagents that ended, the newest id first.
    finished: Vec<Entry>,
    /// What the list draws of the scope.
    list: ListView,
    /// The parentless runs of the lanes met, so that a root that appears is told from one
    /// already known.
    seen_roots: BTreeSet<RunId>,
    /// The lanes to read, for the lanes feature to be told of.
    intents: Vec<LaneIntent>,
    /// The finished subagent the band shows the text of.
    open: Option<RunId>,
    /// The evaluation member the band shows the page of, in the place of a finished run: one
    /// of the two is open at a time.
    eval: Option<EvalKey>,
    /// The runs whose history this view keeps in the cache, with their threads: the stacked
    /// ones and the open one.
    held: BTreeMap<RunId, ThreadId>,
    /// Whether the Agents tab was drawn this frame.
    drawn: bool,
    /// Whether it was drawn in the frame before.
    drawn_before: bool,
    /// What each stacked pane shows.
    modes: modes::Modes,
}

impl SubagentPanes {
    /// Follows what `thread` shows in `cache`; call it once a frame before drawing.
    /// Returns the runs this view no longer keeps the history of (it ends if no tab keeps
    /// it either): those of another thread, or that ended, left the scope or went away and
    /// were not open.
    pub fn sync(
        &mut self,
        thread: Option<&ThreadId>,
        cache: &Cache,
        lanes: Option<&dyn scope::LaneSource>,
    ) -> Vec<RunId> {
        if self.thread.as_ref() != thread {
            self.thread = thread.cloned();
            self.open = None;
            self.eval = None;
            self.modes.clear();
        }
        // A tab that was not drawn reads no lanes: what only it shows is not asked for.
        let lanes = lanes.filter(|_| self.drawn);
        let resolved = scope::resolve(thread, self.scope, cache, lanes, &mut self.seen_roots);
        self.running = resolved.running;
        self.finished = resolved.finished;
        self.list = resolved.list;
        self.intents.extend(resolved.intents);
        // What was open ends with its run: it works again, or is gone.
        if self
            .open
            .as_ref()
            .is_some_and(|open| !self.finished.iter().any(|entry| &entry.run == open))
        {
            self.open = None;
        }
        // A run that ended or went away takes its choices with it; one that works again
        // starts from its transcript.
        let running = &self.running;
        self.modes
            .retain(|run| running.iter().any(|entry| &entry.run == run));
        let mut held: BTreeMap<RunId, ThreadId> = self
            .running
            .iter()
            .map(|entry| (entry.run.clone(), entry.thread.clone()))
            .collect();
        if let Some(entry) = self
            .open
            .as_ref()
            .and_then(|open| self.finished.iter().find(|entry| &entry.run == open))
        {
            held.insert(entry.run.clone(), entry.thread.clone());
        }
        let released = self
            .held
            .keys()
            .filter(|run| !held.contains_key(*run))
            .cloned()
            .collect();
        self.held = held;
        released
    }

    pub fn begin_frame(&mut self) {
        self.drawn_before = self.drawn;
        self.drawn = false;
    }

    /// Whether the tab was drawn in the frame before the one being drawn: the lanes it lists
    /// are read only then, so the first frame it is drawn asks for another.
    pub fn was_drawn(&self) -> bool {
        self.drawn_before
    }

    /// The lanes the frame wants read, once.
    pub fn take_intents(&mut self) -> Vec<LaneIntent> {
        std::mem::take(&mut self.intents)
    }

    /// Asks for the lanes the core refused to be read again.
    pub fn retry_failed(&mut self) {
        let Some(lead) = self.thread.clone() else {
            return;
        };
        self.intents
            .extend(self.list.failed.iter().map(|thread| LaneIntent::Retry {
                thread: thread.clone(),
                lead: lead.clone(),
            }));
    }

    pub fn scope(&self) -> Scope {
        self.scope
    }

    pub fn set_scope(&mut self, scope: Scope) {
        self.scope = scope;
    }

    /// The list's view of the scope.
    pub fn list_view(&self) -> &ListView {
        &self.list
    }

    /// Whether the filter is offered: only a thread that is not itself a lane shows lanes.
    pub fn filter_offered(&self) -> bool {
        self.list.filter
    }

    /// The runs whose history the Agents tab shows this frame and so asks for: each one that
    /// works or waits, whether or not scrolled into view, and the open one, with the thread
    /// that owns each. None while the tab is not drawn.
    pub fn wanted(&self) -> impl Iterator<Item = (&ThreadId, &RunId)> {
        self.held
            .iter()
            .filter(|_| self.drawn)
            .map(|(run, thread)| (thread, run))
    }

    /// Whether the history of `run` is kept for this view.
    pub fn holds(&self, run: &RunId) -> bool {
        self.held.contains_key(run)
    }

    /// The runs this view names, to ask the core for the name of: the stacked ones and the
    /// open one, and each run of a lane thread, which no listing of this thread names, in the
    /// list, the band and the panes alike. A finished run of the thread itself in the band is
    /// not asked for. None while the tab is not drawn.
    pub fn shown_runs(&self) -> impl Iterator<Item = (&ThreadId, &RunId)> {
        let drawn = self.drawn;
        let lanes = self
            .running
            .iter()
            .chain(&self.finished)
            .filter(move |entry| drawn && entry.external())
            .map(|entry| (&entry.thread, &entry.run));
        self.wanted().chain(lanes)
    }

    /// The open finished run and its thread, whose heading names its model.
    pub fn open_owned(&self) -> Option<(&ThreadId, &RunId)> {
        let open = self.open()?;
        self.held
            .get_key_value(open)
            .filter(|_| self.drawn)
            .map(|(run, thread)| (thread, run))
    }

    pub fn running(&self) -> &[Entry] {
        &self.running
    }

    pub fn finished(&self) -> &[Entry] {
        &self.finished
    }

    /// The thread that owns `run`, among the runs the tab shows.
    pub fn owner(&self, run: &RunId) -> Option<&ThreadId> {
        self.running
            .iter()
            .chain(&self.finished)
            .find(|entry| &entry.run == run)
            .map(|entry| &entry.thread)
    }

    pub fn open(&self) -> Option<&RunId> {
        self.open
            .as_ref()
            .filter(|open| self.finished.iter().any(|entry| &entry.run == *open))
    }

    /// The evaluation member open in the band.
    pub fn open_eval(&self) -> Option<&EvalKey> {
        self.eval.as_ref()
    }

    /// Whether the band shows the text of a finished run or the page of an evaluation.
    pub fn is_open(&self) -> bool {
        self.open().is_some() || self.eval.is_some()
    }

    /// Opens the finished `run` in the band, or closes it when it is open already.
    pub fn toggle(&mut self, run: &RunId) {
        if self.open.as_ref() == Some(run) {
            self.open = None;
        } else if self.finished.iter().any(|entry| &entry.run == run) {
            self.open = Some(run.clone());
            self.eval = None;
        }
    }

    /// Opens the evaluation member `key` in the band, or closes it when it is open already.
    /// Returns whether it is open now.
    pub fn toggle_eval(&mut self, key: &EvalKey) -> bool {
        if self.eval.as_ref() == Some(key) {
            self.eval = None;
            return false;
        }
        self.eval = Some(key.clone());
        self.open = None;
        true
    }

    pub fn close(&mut self) {
        self.open = None;
        self.eval = None;
    }

    /// Closes the evaluation open in the band, if any.
    pub fn close_eval(&mut self) {
        self.eval = None;
    }

    fn mark_drawn(&mut self) {
        self.drawn = true;
    }
}

#[cfg(test)]
mod band_eval_tests;
#[cfg(test)]
mod mode_tests;
#[cfg(test)]
mod tests;
