//! What each stacked pane shows: its transcript, or the page or the shell jobs of its run.
//! The choices are the person's, kept for the selected thread while the run works and not
//! saved: nothing here holds a picture, a history or an output, only which one is shown.
use std::collections::BTreeMap;

use workbench_protocol::ids::RunId;

use super::layout::BOTTOM_LINES;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PaneMode {
    #[default]
    Transcript,
    Browser,
    Shell,
}

impl PaneMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Transcript => "Transcript",
            Self::Browser => "Browser",
            Self::Shell => "Shell",
        }
    }
}

#[derive(Default)]
pub struct Modes {
    mode: BTreeMap<RunId, PaneMode>,
    /// The shell job each pane shows, by its unique id; the newest one when none is chosen
    /// or the chosen one is gone.
    job: BTreeMap<RunId, String>,
}

impl Modes {
    pub fn get(&self, run: &RunId) -> PaneMode {
        self.mode.get(run).copied().unwrap_or_default()
    }

    pub fn set(&mut self, run: &RunId, mode: PaneMode) {
        if mode == PaneMode::Transcript {
            self.mode.remove(run);
        } else {
            self.mode.insert(run.clone(), mode);
        }
    }

    pub fn job(&self, run: &RunId) -> Option<&str> {
        self.job.get(run).map(String::as_str)
    }

    pub fn select_job(&mut self, run: &RunId, job_uid: &str) {
        self.job.insert(run.clone(), job_uid.to_owned());
    }

    /// Keeps the choices of the runs `keep` accepts.
    pub fn retain(&mut self, keep: impl Fn(&RunId) -> bool) {
        self.mode.retain(|run, _| keep(run));
        self.job.retain(|run, _| keep(run));
    }

    pub fn clear(&mut self) {
        self.mode.clear();
        self.job.clear();
    }

    /// How many of the last lines every pane keeps under its body: the panes are as tall as
    /// the tallest need, so that changing one's mode moves no other.
    pub fn foot_lines(&self) -> usize {
        if self.mode.is_empty() {
            0
        } else {
            BOTTOM_LINES
        }
    }
}
