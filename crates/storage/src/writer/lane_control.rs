//! Public single-writer entry points for Q/B/C/D. Every mutation is one IMMEDIATE
//! transaction. External hashing, PR refresh and tool-purpose checks stay in runtime.
use super::StorageHandle;
use crate::repo::lane_control as ledger;
use crate::{StorageError, lane_control::*};
impl StorageHandle {
    pub fn forward_lane_question_group(
        &self,
        request: ForwardLaneGroup,
    ) -> Result<Vec<QuestionRouting>, StorageError> {
        self.lane_job(true, move |c| ledger::forward(c, request))
    }
    pub fn lane_progress_anchor(
        &self,
        lane_id: String,
    ) -> Result<LaneProgressAnchor, StorageError> {
        self.lane_job(false, move |c| ledger::progress_anchor(c, &lane_id))
    }
    pub fn observe_lane_stall(
        &self,
        request: ObserveLaneStall,
    ) -> Result<LaneStallEpisode, StorageError> {
        self.lane_job(true, move |c| ledger::observe_stall(c, request))
    }
    pub fn lane_stall_episode(
        &self,
        episode_id: String,
    ) -> Result<Option<LaneStallEpisode>, StorageError> {
        self.lane_job(false, move |c| ledger::episode(c, &episode_id))
    }
    pub fn request_lane_nudge(
        &self,
        request: ObserveLaneStall,
        episode_id: String,
        expected_revision: u64,
    ) -> Result<LaneStallEpisode, StorageError> {
        self.lane_job(true, move |c| {
            ledger::request_nudge(c, request, &episode_id, expected_revision)
        })
    }
    pub fn record_lane_nudge_outcome(
        &self,
        request: ObserveLaneStall,
        episode_id: String,
        expected_revision: u64,
        state: LaneNudgeState,
    ) -> Result<LaneStallEpisode, StorageError> {
        self.lane_job(true, move |c| {
            ledger::nudge_outcome(c, request, &episode_id, expected_revision, state)
        })
    }
    /// Current close projection only; past closes remain immutable after reopening.
    pub fn current_lane_close(
        &self,
        lane_id: String,
    ) -> Result<Option<LaneCloseResult>, StorageError> {
        self.lane_job(false, move |c| ledger::current_close(c, &lane_id))
    }
    /// What the named close record says it withdrew; read only.
    pub fn lane_close_withdrawal(&self, close_id: String) -> Result<CloseWithdrawal, StorageError> {
        self.lane_job(false, move |c| ledger::close_withdrawal(c, &close_id))
    }
    /// Current revisions a close compares; read only.
    pub fn lane_close_context(&self, lane_id: String) -> Result<LaneCloseContext, StorageError> {
        self.lane_job(false, move |c| ledger::close_context(c, &lane_id))
    }
    pub fn lane_verification_target(
        &self,
        lane_id: String,
    ) -> Result<LaneVerificationTarget, StorageError> {
        self.lane_job(false, move |c| ledger::target(c, &lane_id))
    }
    /// No fetch, freshness classification or inference that a brief needs PR facts.
    pub fn lane_pr_evidence(
        &self,
        thread_id: String,
    ) -> Result<Option<LanePrEvidence>, StorageError> {
        self.lane_job(false, move |c| ledger::pr_evidence(c, &thread_id))
    }
    pub fn begin_lane_verification(
        &self,
        request: BeginLaneVerification,
    ) -> Result<LaneVerification, StorageError> {
        self.lane_job(true, move |c| ledger::begin_verification(c, request))
    }
    pub fn lane_verification(
        &self,
        id: VerificationId,
    ) -> Result<Option<LaneVerification>, StorageError> {
        self.lane_job(false, move |c| ledger::verification(c, id))
    }
    /// The Reviewer ended without a complete submission; a completed review is unchanged.
    pub fn incomplete_lane_verification(
        &self,
        id: VerificationId,
        run_id: String,
    ) -> Result<LaneVerification, StorageError> {
        self.lane_job(true, move |c| {
            ledger::incomplete_verification(c, id, &run_id)
        })
    }
    /// Runtime supplies the authenticated run ID, never a tool argument.
    pub fn submit_lane_verification(
        &self,
        id: VerificationId,
        run_id: String,
        result: LaneVerificationSubmission,
        at_ns: i64,
    ) -> Result<LaneVerification, StorageError> {
        self.lane_job(true, move |c| ledger::submit(c, id, &run_id, result, at_ns))
    }
    /// Persist the normal Reviewer Done snapshot before calling this method.
    pub fn complete_lane_verification(
        &self,
        id: VerificationId,
        run_id: String,
        at_ns: i64,
    ) -> Result<LaneVerification, StorageError> {
        self.lane_job(true, move |c| {
            ledger::complete_verification(c, id, &run_id, at_ns)
        })
    }
    /// The close transaction compares the lane's revisions, latest Ready and brief, and
    /// the caller's root. It reads no artifact, Git or GitHub state.
    pub fn close_lane(&self, request: CloseLane) -> Result<LaneCloseResult, StorageError> {
        self.close_lane_with_reminders(request)
            .map(|(result, _)| result)
    }
    /// As [`Self::close_lane`], also returning the reminders the close cancelled so the
    /// caller can announce them: the undelivered ones an agent registered on the lane's
    /// thread. They are cancelled in the close transaction, through the same step as an
    /// explicit cancel, so a delivery receipt that committed first stands.
    pub fn close_lane_with_reminders(
        &self,
        request: CloseLane,
    ) -> Result<(LaneCloseResult, Vec<crate::reminders::ReminderChange>), StorageError> {
        self.close_archive_job(move |c| ledger::close_lane(c, request))
    }
    /// Decides the archive of the oldest lane whose explicit-close grace ended at `cutoff_ns`, at
    /// `now_ns`, and returns its id (`None` when no lane is due). It only records the decision and the
    /// pending projection; the sidebar and `threads.archived` follow through the projection.
    pub fn archive_due_lane_close(
        &self,
        cutoff_ns: i64,
        now_ns: i64,
    ) -> Result<Option<String>, StorageError> {
        self.close_archive_job(move |c| ledger::archive_due_close(c, cutoff_ns, now_ns))
    }
    /// Derived unresolved state; does not mark anything read or append input.
    pub fn lane_attention(
        &self,
        filter: LaneAttentionFilter,
        cursor: Option<String>,
        limit: usize,
    ) -> Result<LaneAttentionPage, StorageError> {
        self.lane_job(false, move |c| ledger::attention(c, filter, cursor, limit))
    }
}

impl StorageHandle {
    /// Owned observation CAS; no new episode or renewed nudge allowance.
    pub fn reclassify_lane_stall(
        &self,
        request: ObserveLaneStall,
        episode_id: String,
        expected_revision: u64,
    ) -> Result<LaneStallEpisode, StorageError> {
        self.lane_job(true, move |c| {
            ledger::reclassify_stall(c, request, &episode_id, expected_revision)
        })
    }
}
