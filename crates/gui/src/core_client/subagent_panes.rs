//! The Subagents tab's own view of a thread's subagents, in place of docking a tab of
//! their own for each: the runs that work or wait are stacked as panes under the list of
//! runs, and the ones that ended are offered in a band to read one at a time. Nothing here
//! moves a dock tab or takes the focus, whatever a run does; the tabs opened with Open
//! pane stay as they are (see [`super::run_tabs`]).
//!
//! The set comes from the projection ([`Cache::runs`]): every run of the selected thread
//! that has a parent, however deep and whichever root it hangs from. This holds only
//! which runs are in which group and which finished one is open: the history, the
//! pictures and the unread marks stay where they are kept.
use std::collections::BTreeSet;

use workbench_protocol::ids::{RunId, ThreadId};
use workbench_protocol::views::RunPhase;

use super::cache::Cache;
use super::features::evaluation::related::EvalKey;

mod band;
mod browser_mode;
mod column;
pub mod layout;
mod modes;
mod shell_mode;
mod tab;
mod tail;

pub use tab::show;

/// Whether `phase` is one of a run that works or waits: it is stacked as a pane. The
/// others ended, and are offered in the band.
pub const fn is_running(phase: RunPhase) -> bool {
    matches!(
        phase,
        RunPhase::Pending
            | RunPhase::Running
            | RunPhase::WaitingForUser
            | RunPhase::WaitingForApproval
    )
}

#[derive(Default)]
pub struct SubagentPanes {
    thread: Option<ThreadId>,
    /// The subagents that work or wait, in run id order.
    running: Vec<RunId>,
    /// The subagents that ended, the newest id first.
    finished: Vec<RunId>,
    /// The finished subagent the band shows the text of.
    open: Option<RunId>,
    /// The evaluation member the band shows the page of, in the place of a finished run: one
    /// of the two is open at a time.
    eval: Option<EvalKey>,
    /// The runs whose history this view keeps in the cache: the stacked ones and the open one.
    held: BTreeSet<RunId>,
    /// Whether the Subagents tab was drawn this frame.
    drawn: bool,
    /// What each stacked pane shows.
    modes: modes::Modes,
}

impl SubagentPanes {
    /// Follows the runs of `thread` in `cache`; call it once a frame before drawing.
    /// Returns the runs this view no longer keeps the history of (it ends if no tab keeps
    /// it either): those of another thread, or that ended or went away and were not open.
    pub fn sync(&mut self, thread: Option<&ThreadId>, cache: &Cache) -> Vec<RunId> {
        if self.thread.as_ref() != thread {
            self.thread = thread.cloned();
            self.open = None;
            self.eval = None;
            self.modes.clear();
        }
        self.running.clear();
        self.finished.clear();
        if let Some(thread) = thread {
            for run in cache.runs.values() {
                if &run.thread != thread || run.parent_run.is_none() {
                    continue;
                }
                if is_running(run.phase) {
                    self.running.push(run.id.clone());
                } else {
                    self.finished.push(run.id.clone());
                }
            }
        }
        // A run read first (a map is in id order) is also the one that began first.
        self.finished.reverse();
        // What was open ends with its run: it works again, or is gone.
        if self
            .open
            .as_ref()
            .is_some_and(|open| !self.finished.contains(open))
        {
            self.open = None;
        }
        // A run that ended or went away takes its choices with it; one that works again
        // starts from its transcript.
        let running = &self.running;
        self.modes.retain(|run| running.contains(run));
        let held: BTreeSet<RunId> = self.running.iter().chain(&self.open).cloned().collect();
        let released = self.held.difference(&held).cloned().collect();
        self.held = held;
        released
    }

    pub fn begin_frame(&mut self) {
        self.drawn = false;
    }

    /// The runs whose history the Subagents tab shows this frame and so asks for: each
    /// one that works or waits, whether or not scrolled into view, and the open one.
    /// None while the tab is not drawn.
    pub fn wanted(&self) -> impl Iterator<Item = (&ThreadId, &RunId)> {
        let thread = self.thread.as_ref().filter(|_| self.drawn);
        thread
            .into_iter()
            .flat_map(|thread| self.held.iter().map(move |run| (thread, run)))
    }

    /// Whether the history of `run` is kept for this view.
    pub fn holds(&self, run: &RunId) -> bool {
        self.held.contains(run)
    }

    /// The runs this view names, to ask the core for the name and model of: the stacked
    /// ones and the open one, not every finished one in the band. None while the tab is
    /// not drawn.
    pub fn shown_runs(&self) -> impl Iterator<Item = (&ThreadId, &RunId)> {
        self.wanted()
    }

    pub fn running(&self) -> &[RunId] {
        &self.running
    }

    pub fn finished(&self) -> &[RunId] {
        &self.finished
    }

    pub fn open(&self) -> Option<&RunId> {
        self.open.as_ref().filter(|_| !self.finished.is_empty())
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
        } else if self.finished.contains(run) {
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
