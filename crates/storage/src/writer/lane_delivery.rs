//! Public single-writer lane delivery API.
use super::StorageHandle;
use crate::{StorageError, lane_delivery::*};
impl StorageHandle {
    /// Commits question, responder routing and optional outbox. Capacity failure is a durable bounded diagnostic; no question is inserted.
    pub fn create_lane_question(
        &self,
        lane_id: String,
        question: event_bus::UserQuestion,
        requester: QuestionRequester,
        binding: LaneDeliveryBinding,
        at_ns: i64,
    ) -> Result<LaneQuestionCreated, StorageError> {
        Ok(
            match self.create_lane_questions(lane_id, vec![question], requester, binding, at_ns)? {
                LaneQuestionCreated::Created(mut questions) => {
                    LaneQuestionCreated::Created(Box::new(questions.remove(0)))
                }
                LaneQuestionCreated::CapacityBlocked(diagnostic) => {
                    LaneQuestionCreated::CapacityBlocked(diagnostic)
                }
            },
        )
    }

    /// Commit all questions, routes and outbox notices, or none. A capacity
    /// rejection commits only one diagnostic update for the entire request.
    pub fn create_lane_questions(
        &self,
        lane_id: String,
        questions: Vec<event_bus::UserQuestion>,
        requester: QuestionRequester,
        binding: LaneDeliveryBinding,
        at_ns: i64,
    ) -> Result<LaneQuestionCreated<Vec<event_bus::UserQuestion>>, StorageError> {
        self.create_lane_question_group(lane_id, questions, requester, binding, at_ns, None)
    }

    /// [`Self::create_lane_questions`] with what the group refers to. A lane-routed group
    /// cannot replace another one.
    pub fn create_lane_question_group(
        &self,
        lane_id: String,
        questions: Vec<event_bus::UserQuestion>,
        requester: QuestionRequester,
        binding: LaneDeliveryBinding,
        at_ns: i64,
        extras: Option<crate::question_refs::AskExtras>,
    ) -> Result<LaneQuestionCreated<Vec<event_bus::UserQuestion>>, StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::create_questions(
                conn,
                &lane_id,
                questions,
                requester,
                binding,
                at_ns,
                extras.as_ref(),
            )
        })
    }
    /// CAS answer/route mutation of a whole group in one transaction; publish the returned
    /// projections as UserQuestionUpdated after commit. Runtime authenticates lead and holds
    /// its ownership mutation guard.
    pub fn mutate_lane_question_group(
        &self,
        request: LaneGroupMutation,
    ) -> Result<Vec<event_bus::UserQuestion>, StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::mutate_group(conn, request)
        })
    }
    /// Canonical responder routing, separate from continuation links. None means legacy routing.
    pub fn lane_question_routing(
        &self,
        question_id: String,
    ) -> Result<Option<QuestionRouting>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::routing(conn, &question_id)
        })
    }
    /// How a lead handed the question to the user (`route_to_user`), from the route's recorded
    /// operation; `None` when that is not the operation or cannot be read as one. Read only.
    pub fn lane_question_forwarding(
        &self,
        question_id: String,
    ) -> Result<Option<LaneQuestionForwarding>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::forwarding(conn, &question_id)
        })
    }
    /// Bounded current-lead inbox, not the lead run's 32-question inheritance set.
    pub fn lane_questions(
        &self,
        lead_thread_id: String,
        cursor: Option<LaneQuestionCursor>,
    ) -> Result<LaneQuestionPage, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::questions(conn, &lead_thread_id, cursor)
        })
    }
    /// Atomically appends a new report and its semantic notification. Never backfills historical reports.
    pub fn append_lane_report_with_delivery(
        &self,
        lane_id: String,
        expected_management_revision: u64,
        report: crate::lanes::LaneReportInput,
        at_ns: i64,
    ) -> Result<crate::lanes::LaneReportAppended, StorageError> {
        self.close_archive_job(move |conn| {
            crate::repo::lane_delivery::append_report(
                conn,
                &lane_id,
                expected_management_revision,
                report,
                at_ns,
            )
        })
    }
    /// [`Self::append_lane_report_with_delivery`] only while the lane still runs `root_run_id`
    /// at `expected_generation`, checked in the same transaction; `None`, with no report or
    /// notice, when either changed.
    pub fn append_lane_report_for_root(
        &self,
        lane_id: String,
        expected_management_revision: u64,
        expected_generation: u64,
        root_run_id: String,
        report: crate::lanes::LaneReportInput,
        at_ns: i64,
    ) -> Result<Option<crate::lanes::LaneReportAppended>, StorageError> {
        self.close_archive_job(move |conn| {
            crate::repo::lane_delivery::append_report_for_root(
                conn,
                &lane_id,
                expected_management_revision,
                expected_generation,
                &root_run_id,
                report,
                at_ns,
            )
        })
    }
    /// Atomically records actual user input acceptance and a reference-only intervention notice.
    pub fn accept_lane_user_input(
        &self,
        lane_id: String,
        receipt: crate::HostInputReceipt,
    ) -> Result<(), StorageError> {
        self.close_archive_job(move |conn| {
            crate::repo::lane_delivery::accept_input(conn, &lane_id, receipt)
        })
    }
    /// Bounded durable inbox for either lead or lane destination; IDs remain stable across claims.
    pub fn lane_inbox(
        &self,
        destination: String,
        after: String,
    ) -> Result<Vec<LaneNotification>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::inbox(conn, &destination, &after)
        })
    }
    /// The lead's notification listing: [`Self::lane_inbox`] minus acknowledged notices
    /// of closed lanes. Unread notices are never hidden.
    pub fn lane_lead_inbox(
        &self,
        destination: String,
        after: String,
    ) -> Result<Vec<LaneNotification>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::lead_inbox(conn, &destination, &after)
        })
    }
    /// Reads the durable epoch/Stop/owner without creating a binding. Use its epoch
    /// for rebind/claim after restart, including when the previous bind reply was lost.
    pub fn lane_delivery_destination(
        &self,
        thread_id: String,
    ) -> Result<Option<LaneDeliveryDestination>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::destination(conn, &thread_id)
        })
    }
    /// CAS root/owner/Stop binding. The caller authenticates explicit resume; progress alone never clears Stop.
    pub fn bind_lane_delivery_destination(
        &self,
        thread_id: String,
        expected_epoch: u64,
        owner: LaneDeliveryOwner,
        action: LaneDestinationAction,
    ) -> Result<u64, StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::bind_destination(
                conn,
                &thread_id,
                expected_epoch,
                owner,
                action,
            )
        })
    }
    /// Claims one bounded batch, single-flight per destination. Lease expiry uses the injected clock.
    /// After fencing an expired/no lease, repairs already-received notices before
    /// wake filtering (even for suppressed lanes). Empty may commit receipt-only ACKs;
    /// it never requires a snapshot rewrite or a runtime wake.
    pub fn claim_lane_deliveries(
        &self,
        request: LaneClaimRequest,
    ) -> Result<LaneClaimResult, StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::claim(conn, request)
        })
    }
    /// Read-only fencing check for wake admission: owner/Stop, claim token/lease,
    /// membership, and each notification's current management revision.
    /// Runtime must serialize the check and restore with management transitions.
    pub fn validate_lane_delivery_claim(
        &self,
        claim: LaneDeliveryClaim,
        now_ns: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::validate_claim(conn, &claim, now_ns)
        })
    }
    /// Releases a current claim without losing pending notices. Stale epochs/tokens cannot release newer work.
    pub fn nack_lane_delivery(
        &self,
        claim: LaneDeliveryClaim,
        reason: LaneDeliveryNack,
        now_ns: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::nack(conn, &claim, reason, now_ns)
        })
    }
    /// Snapshot + non-user receipts + completed-root wake guards in one transaction.
    /// Fully received retries return None without rewriting history or counting again.
    pub fn accept_lane_delivery(
        &self,
        claim: LaneDeliveryClaim,
        write: crate::thread_index::SnapshotWrite,
        now_ns: i64,
    ) -> Result<Option<crate::thread_index::SnapshotReceipt>, StorageError> {
        self.close_archive_job(move |conn| {
            crate::repo::lane_delivery::accept_delivery(conn, &claim, write, now_ns, true)
        })
    }
    /// Requires durable receipts; retry repairs ACK without re-appending input.
    pub fn ack_lane_delivery(
        &self,
        claim: LaneDeliveryClaim,
        now_ns: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::ack(conn, &claim, now_ns)
        })
    }
    /// Receipt IDs already committed, including across compaction; exclude them before constructing a delivery snapshot.
    pub fn lane_delivery_received_ids(
        &self,
        claim: LaneDeliveryClaim,
    ) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::receipt_ids(conn, &claim)
        })
    }
    /// Resolves only unread Host answer bodies for this exact live claim. A
    /// missing entry is unavailable; an error must not be treated as missing.
    pub fn lane_delivery_unreceived_user_answers(
        &self,
        claim: LaneDeliveryClaim,
        now_ns: i64,
    ) -> Result<std::collections::HashMap<String, String>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::unreceived_user_answers(conn, &claim, now_ns)
        })
    }
    /// The presentation line of each unread question notice that stands for its group, for
    /// this exact live claim. A missing entry is delivered by reference only.
    pub fn lane_delivery_unreceived_question_groups(
        &self,
        claim: LaneDeliveryClaim,
        now_ns: i64,
    ) -> Result<std::collections::HashMap<String, String>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::unreceived_question_groups(conn, &claim, now_ns)
        })
    }
    /// Bounded recovery scan for startup, ownership acquisition or user-input redrive.
    pub fn pending_lane_delivery_destinations(
        &self,
        after: String,
    ) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::pending_destinations(conn, &after)
        })
    }
    /// Durable per-source guard; root generation and ownership changes do not reset it.
    pub fn lane_wake_guard(&self, lane_id: String) -> Result<LaneWakeGuard, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::guard(conn, &lane_id)
        })
    }
    /// CAS guard update. Only actual user input/resume or a known changed immutable artifact resets it.
    pub fn update_lane_wake_guard(
        &self,
        lane_id: String,
        expected_revision: u64,
        signal: LaneGuardSignal,
    ) -> Result<LaneWakeGuard, StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::update_guard(conn, &lane_id, expected_revision, signal)
        })
    }
    /// The lane's single bounded durable question_capacity_blocked diagnostic.
    pub fn lane_question_capacity_diagnostic(
        &self,
        lane_id: String,
    ) -> Result<Option<QuestionCapacityBlocked>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::capacity_diagnostic(conn, &lane_id)
        })
    }
}

impl StorageHandle {
    /// Validate a live claim and snapshot, and read/create its recovery episode.
    /// Preparing is not an attempt; callers must not restore a suppressed episode.
    pub fn prepare_lane_recovery(
        &self,
        claim: LaneDeliveryClaim,
        now_ns: i64,
    ) -> Result<LaneRecoveryAttempt, StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::prepare_recovery(conn, &claim, now_ns)
        })
    }
    /// Only after an actual restore failed. Episode + optional Report + outbox
    /// commit together. A claim token is counted once, never used as identity.
    pub fn record_lane_recovery_failure(
        &self,
        claim: LaneDeliveryClaim,
        attempt: LaneRecoveryAttempt,
        now_ns: i64,
    ) -> Result<LaneRecoveryFailure, StorageError> {
        self.record_lane_recovery_failure_of(
            claim,
            attempt,
            now_ns,
            LaneRecoveryFailureKind::RestoreFailed,
        )
    }
    /// [`Self::record_lane_recovery_failure`] with the failure's class: a
    /// `ChatResumeRequired` failure suppresses the episode at once.
    pub fn record_lane_recovery_failure_of(
        &self,
        claim: LaneDeliveryClaim,
        attempt: LaneRecoveryAttempt,
        now_ns: i64,
        kind: LaneRecoveryFailureKind,
    ) -> Result<LaneRecoveryFailure, StorageError> {
        self.close_archive_job(move |conn| {
            crate::repo::lane_delivery::fail_recovery(conn, &claim, attempt, now_ns, kind)
        })
    }
    /// The same for a pull request claim, whose episode is the destination's.
    pub fn record_pr_recovery_failure_of(
        &self,
        claim: crate::pull_request_auto_fix::PrDeliveryClaim,
        attempt: LaneRecoveryAttempt,
        now_ns: i64,
        kind: LaneRecoveryFailureKind,
    ) -> Result<LaneRecoveryFailure, StorageError> {
        self.close_archive_job(move |conn| {
            crate::repo::lane_delivery::fail_recovery(conn, &claim, attempt, now_ns, kind)
        })
    }
    pub fn resolve_lane_recovery(&self, attempt: LaneRecoveryAttempt) -> Result<(), StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::resolve_recovery(conn, attempt)
        })
    }
    pub fn lane_recovery_episode(
        &self,
        episode_id: String,
    ) -> Result<Option<LaneRecoveryEpisode>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::recovery_episode(conn, &episode_id)
        })
    }
}

impl StorageHandle {
    pub fn prepare_lane_destination_recovery(
        &self,
        thread: String,
        expected_epoch: u64,
        owner: LaneDeliveryOwner,
        token: String,
    ) -> Result<LaneRecoveryAttempt, StorageError> {
        self.lane_job(true, move |conn| {
            crate::repo::lane_delivery::prepare_destination_recovery(
                conn,
                &thread,
                expected_epoch,
                owner,
                token,
            )
        })
    }
    pub fn record_lane_destination_recovery_failure(
        &self,
        attempt: LaneRecoveryAttempt,
        now_ns: i64,
    ) -> Result<LaneRecoveryFailure, StorageError> {
        self.record_lane_destination_recovery_failure_of(
            attempt,
            now_ns,
            LaneRecoveryFailureKind::RestoreFailed,
        )
    }
    pub fn record_lane_destination_recovery_failure_of(
        &self,
        attempt: LaneRecoveryAttempt,
        now_ns: i64,
        kind: LaneRecoveryFailureKind,
    ) -> Result<LaneRecoveryFailure, StorageError> {
        self.close_archive_job(move |conn| {
            crate::repo::lane_delivery::fail_destination_recovery(conn, attempt, now_ns, kind)
        })
    }
    /// The destination's episode suppressed by a single `ChatResumeRequired` failure of
    /// `root`'s unchanged snapshot, if any. Read only: it creates no episode.
    pub fn lane_chat_resume_suppression(
        &self,
        thread: String,
        root: String,
    ) -> Result<Option<LaneRecoveryEpisode>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::chat_resume_suppression(conn, &thread, &root)
        })
    }
}

impl StorageHandle {
    pub fn active_lane_recovery(
        &self,
        thread: String,
    ) -> Result<Option<LaneRecoveryEpisode>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::active_recovery(conn, &thread)
        })
    }
}

impl StorageHandle {
    /// Includes resolved sources so a late restore callback cannot replace Ready.
    pub fn latest_lane_recovery(
        &self,
        thread: String,
    ) -> Result<Option<LaneRecoveryEpisode>, StorageError> {
        self.lane_job(false, move |conn| {
            crate::repo::lane_delivery::latest_recovery(conn, &thread)
        })
    }
}
