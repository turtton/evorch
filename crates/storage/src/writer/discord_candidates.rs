use super::StorageHandle;
use crate::{StorageError, discord_candidate::*, repo::discord_candidates as repo};

impl StorageHandle {
    /// The owner's choice of lead for an intake (`None` for no lead). A different lead is a new
    /// revision; the candidates of the older ones are retired in the same transaction.
    pub fn set_discord_candidate_route(
        &self,
        intake: DiscordCandidateIntake,
        lead_thread: Option<String>,
    ) -> Result<DiscordCandidateRoute, StorageError> {
        self.lane_job(true, move |c| {
            repo::set_route(c, &intake, lead_thread.as_deref())
        })
    }

    /// Decide whether a candidate may wait for its lead and store it, with the message it stands
    /// for, in one transaction. A message that has a live candidate keeps it.
    pub fn enqueue_discord_candidate(
        &self,
        proposal: DiscordCandidateProposal,
        now_ms: i64,
    ) -> Result<DiscordCandidateEnqueue, StorageError> {
        self.lane_job(true, move |c| repo::enqueue(c, &proposal, now_ms))
    }

    /// The next candidate of a lead that may be shown, with its room of unattended presentations
    /// taken before the lead is woken.
    pub fn reserve_discord_candidate(
        &self,
        claim: DiscordCandidateClaim,
    ) -> Result<DiscordCandidateReservation, StorageError> {
        self.lane_job(true, move |c| repo::reserve(c, &claim))
    }

    /// The lead run took the reserved candidate: the receipt and the delivered state commit
    /// together, once.
    pub fn commit_discord_candidate_delivery(
        &self,
        candidate_id: String,
        lead_run_id: String,
        core_epoch: String,
        now_ms: i64,
    ) -> Result<DiscordCandidateDelivery, StorageError> {
        self.lane_job(true, move |c| {
            repo::commit_delivery(c, &candidate_id, &lead_run_id, &core_epoch, now_ms)
        })
    }

    /// Give a reserved room back. With `hold` the candidate waits for the owner to act on the lead.
    /// `true` when this core had it reserved.
    pub fn release_discord_candidate(
        &self,
        candidate_id: String,
        core_epoch: String,
        hold: bool,
    ) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| {
            repo::release(c, &candidate_id, &core_epoch, hold)
        })
    }

    /// Reservations another core left behind ended in the dark: their rooms come back and the
    /// candidates wait for the owner. Returns how many.
    pub fn settle_orphaned_discord_candidates(
        &self,
        core_epoch: String,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| repo::settle_orphans(c, &core_epoch))
    }

    /// The owner acted on a lead of the project (input, or an explicit resume): the unattended
    /// count starts again. `false` when no route of the project names that lead.
    pub fn note_discord_lead_intervention(
        &self,
        project_key: String,
        lead_thread: String,
    ) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| {
            repo::note_intervention(c, &project_key, &lead_thread)
        })
    }

    /// What a lead says of a candidate it took. Committed together with the outcome row, whatever
    /// the intake is doing; the intake is not loaded or woken.
    pub fn record_discord_candidate_outcome(
        &self,
        record: DiscordOutcomeRecord,
        now_ms: i64,
    ) -> Result<DiscordOutcomeRecorded, StorageError> {
        self.lane_job(true, move |c| repo::record_outcome(c, &record, now_ms))
    }

    /// The recorded outcomes of an intake it has not taken, oldest first.
    pub fn pending_discord_candidate_outcomes(
        &self,
        intake_thread: String,
        limit: usize,
    ) -> Result<DiscordPendingOutcomes, StorageError> {
        self.lane_job(true, move |c| {
            repo::pending_outcomes(c, &intake_thread, limit)
        })
    }

    /// The intake run took an outcome: its receipt, set once.
    pub fn commit_discord_candidate_outcome_delivery(
        &self,
        candidate_id: String,
        outcome: DiscordCandidateOutcome,
        intake_run_id: String,
        now_ms: i64,
    ) -> Result<DiscordOutcomeDelivery, StorageError> {
        self.lane_job(true, move |c| {
            repo::commit_outcome_delivery(c, &candidate_id, outcome, &intake_run_id, now_ms)
        })
    }

    /// A look at Discord showed the candidate must not be shown (the author is hidden or quiet, the
    /// message is gone, the connection moved on): it is retired and never offered late. `true` when
    /// a live candidate was retired.
    pub fn retire_discord_candidate(&self, candidate_id: String) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| repo::retire(c, &candidate_id))
    }

    pub fn discord_candidate_route(
        &self,
        intake: DiscordCandidateIntake,
    ) -> Result<Option<DiscordCandidateRoute>, StorageError> {
        self.lane_job(false, move |c| repo::route(c, &intake))
    }

    pub fn discord_candidate(
        &self,
        candidate_id: String,
    ) -> Result<Option<DiscordCandidateRow>, StorageError> {
        self.lane_job(false, move |c| repo::candidate(c, &candidate_id))
    }

    /// The message a live candidate stands for.
    pub fn discord_candidate_post(
        &self,
        candidate_id: String,
    ) -> Result<Option<DiscordCandidatePost>, StorageError> {
        self.lane_job(false, move |c| repo::post(c, &candidate_id))
    }

    pub fn discord_candidate_budget(
        &self,
        project_key: String,
    ) -> Result<DiscordCandidateBudget, StorageError> {
        self.lane_job(false, move |c| repo::budget(c, &project_key))
    }
}
