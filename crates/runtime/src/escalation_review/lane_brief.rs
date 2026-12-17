//! Review-only view of the lane ledger. A launch projection or conversation
//! message is not the authoritative brief, and workspace declarations are not grants.
use event_bus::lane::LaneInput;
use serde::Serialize;

use super::{EvidenceStamp, ReviewError, ReviewRunContext, UnsyncedCause};
use crate::{AgentRuntime, RunId};

/// The ledger state a lane review was prepared against: the exact brief, the current
/// management of the lane and, when the lead's evidence was read, its identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaneStamp {
    generation: u64,
    brief_revision: u64,
    management_revision: u64,
    lead: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct LaneBriefEvidence {
    pub(super) brief_revision: u64,
    #[serde(skip)]
    generation: u64,
    #[serde(skip)]
    management_revision: u64,
    /// The lead thread now managing the lane; none once the lane is detached.
    #[serde(skip)]
    lead_thread_id: Option<String>,
    objective: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inputs: Vec<LaneInput>,
    deliverables: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    acceptance_criteria: Vec<String>,
    constraints: Vec<String>,
}

impl From<storage::lanes::LaneRecord> for LaneBriefEvidence {
    fn from(lane: storage::lanes::LaneRecord) -> Self {
        // The ledger validates per-field and total brief size on writes. Keep a
        // separate bound on the view instead of relying on stored input sizes.
        // Do not silently drop trailing constraints: an oversized view fails
        // closed at the review entry below.
        Self {
            brief_revision: lane.brief_revision,
            generation: lane.generation,
            management_revision: lane.management_revision,
            lead_thread_id: lane
                .lead_thread_id
                .filter(|_| lane.detached_since_management_revision.is_none()),
            objective: lane.brief.objective,
            inputs: lane.brief.inputs,
            deliverables: lane.brief.deliverables,
            acceptance_criteria: lane.brief.acceptance_criteria,
            constraints: lane.brief.constraints,
        }
    }
}

impl LaneBriefEvidence {
    pub(super) const fn stamp(&self, lead: Option<u64>) -> LaneStamp {
        LaneStamp {
            generation: self.generation,
            brief_revision: self.brief_revision,
            management_revision: self.management_revision,
            lead,
        }
    }

    pub(super) fn lead_thread_id(&self) -> Option<&str> {
        self.lead_thread_id.as_deref()
    }

    /// The agent-written texts of the brief, where a question ID may be cited.
    pub(super) fn texts(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.objective.as_str())
            .chain(self.inputs.iter().map(|input| input.value.as_str()))
            .chain(self.deliverables.iter().map(String::as_str))
            .chain(self.acceptance_criteria.iter().map(String::as_str))
            .chain(self.constraints.iter().map(String::as_str))
    }
}

impl AgentRuntime {
    pub(super) fn review_run(&self, run: RunId) -> Option<ReviewRunContext> {
        self.shared.review_runs.lock().ok()?.get(&run).cloned()
    }

    pub(super) fn review_lane_brief(
        &self,
        run: &ReviewRunContext,
    ) -> Result<Option<LaneBriefEvidence>, ReviewError> {
        let root = run
            .root_run_id
            .parse()
            .map_err(|_| ReviewError::Unsynced(UnsyncedCause::LaneBrief))?;
        let Some(store) = self.shared.run_store.get() else {
            return Ok(None);
        };
        let lane = store
            .review_lane(&run.root_run_id, self.goal_thread(root).as_deref())
            .map_err(|_| ReviewError::Unsynced(UnsyncedCause::LaneBrief))?
            .map(LaneBriefEvidence::from);
        if let Some(brief) = &lane {
            let json = serde_json::to_string(brief)
                .map_err(|_| ReviewError::Unsynced(UnsyncedCause::LaneBrief))?;
            // Up to six JSON bytes per input byte, plus keys and array delimiters.
            if json.len() > 6 * event_bus::LANE_BRIEF_MAX_BYTES + 8192 {
                return Err(ReviewError::Unsynced(UnsyncedCause::LaneBrief));
            }
        }
        Ok(lane)
    }

    pub(crate) fn current_review_stamp(&self, run: RunId) -> Option<EvidenceStamp> {
        let review = self.review_run(run)?;
        let brief = self.review_lane_brief(&review).ok()?;
        let mut stamp = review.stamp();
        stamp.lane = brief
            .as_ref()
            .map(|brief| brief.stamp(self.lead_stamp(brief)));
        Some(stamp)
    }
}
