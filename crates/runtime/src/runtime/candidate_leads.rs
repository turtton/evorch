//! What the runtime knows from memory about a root a Discord candidate may go to (ADR 0049 §7).
//! Nothing here reads storage or Discord, and nothing wakes a run.
use std::path::PathBuf;

use event_bus::AgentRunPhase;

use super::{AgentRuntime, RunId, lock_runs};
use crate::{Role, RunPurpose};

/// A root as the live registry holds it.
pub(crate) struct LiveLead {
    /// Running, waiting or about to start, and not an archived waiting root.
    pub(crate) live: bool,
    /// A conversation root of the owner: an orchestrator with no parent, no lane scope and the
    /// general purpose. An intake, a setup assistant, a lane root and every child is not.
    pub(crate) normal: bool,
    pub(crate) project_root: Option<PathBuf>,
}

impl AgentRuntime {
    pub(crate) fn live_lead_entry(&self, run: RunId) -> Option<LiveLead> {
        let runs = lock_runs(&self.shared.runs);
        let entry = runs.get(&run)?;
        Some(LiveLead {
            live: entry.archived_waiting.is_none()
                && matches!(
                    *entry.phase_rx.borrow(),
                    AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
                ),
            normal: entry.role == Role::Orchestrator
                && entry.parent.is_none()
                && entry.config.lane_scope.is_none()
                && matches!(entry.config.purpose, RunPurpose::General),
            project_root: entry.config.project_root.clone(),
        })
    }

    /// The candidates the run holds for its next safe boundary: they wake a `wait`, and are not
    /// shown as anything but what they are.
    pub(crate) fn wait_candidate_deliveries(&self, caller: RunId) -> Vec<String> {
        self.shared.lanes.delivery.candidates.pending_ids(caller)
    }
}
