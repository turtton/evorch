//! Review-only view of the lane ledger. A launch projection or conversation
//! message is not the authoritative brief, and workspace declarations are not grants.
use event_bus::lane::LaneInput;
use serde::Serialize;

use super::{EvidenceStamp, ReviewError, ReviewRunContext, UnsyncedCause};
use crate::{AgentRuntime, RunId};

#[derive(Debug, Clone, Serialize)]
pub(super) struct LaneBriefEvidence {
    pub(super) brief_revision: u64,
    #[serde(skip)]
    generation: u64,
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
            objective: lane.brief.objective,
            inputs: lane.brief.inputs,
            deliverables: lane.brief.deliverables,
            acceptance_criteria: lane.brief.acceptance_criteria,
            constraints: lane.brief.constraints,
        }
    }
}

impl LaneBriefEvidence {
    pub(super) const fn stamp(&self) -> (u64, u64) {
        (self.generation, self.brief_revision)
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
        stamp.lane = brief.as_ref().map(LaneBriefEvidence::stamp);
        Some(stamp)
    }
}
