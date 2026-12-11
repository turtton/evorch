//! Public single-writer API of the local side of core federation (ADR 0050).
use super::StorageHandle;
use crate::StorageError;
use crate::federation_link::*;
use crate::lane_delivery::{LaneClaimRequest, LaneDeliveryNack};
use crate::repo::{federation_link as repo, lane_delivery as outbox};
use crate::thread_index::{SnapshotReceipt, SnapshotWrite};

impl StorageHandle {
    pub fn federation_link_peer_id(&self) -> Result<String, StorageError> {
        self.lane_job(false, repo::peer_id)
    }

    pub fn federation_ensure_binding(
        &self,
        cluster: String,
        kube_context: String,
        namespace: String,
    ) -> Result<String, StorageError> {
        self.lane_job(true, move |c| {
            repo::ensure_binding(c, &cluster, &kube_context, &namespace)
        })
    }

    pub fn federation_binding(&self, id: String) -> Result<Option<Binding>, StorageError> {
        self.lane_job(false, move |c| repo::binding(c, &id))
    }

    pub fn federation_bindings(&self) -> Result<Vec<Binding>, StorageError> {
        self.lane_job(false, repo::bindings)
    }

    pub fn federation_binding_has_work(&self, id: String) -> Result<bool, StorageError> {
        self.lane_job(false, move |c| repo::binding_has_work(c, &id))
    }

    pub fn federation_any_work(&self) -> Result<bool, StorageError> {
        self.lane_job(false, repo::any_work)
    }

    pub fn federation_halt(
        &self,
        binding_id: String,
        reason: String,
        detail: String,
        now: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| {
            repo::halt(c, &binding_id, &reason, &detail, now)
        })
    }

    pub fn federation_register_result(
        &self,
        binding_id: String,
        registration: Registration,
        now: i64,
    ) -> Result<RegisterOutcome, StorageError> {
        self.lane_job(true, move |c| {
            repo::register_result(c, &binding_id, &registration, now)
        })
    }

    pub fn federation_accept_page(
        &self,
        binding_id: String,
        cursor: u64,
        instance: String,
        page: IncomingPage,
        now: i64,
    ) -> Result<AcceptOutcome, StorageError> {
        self.lane_job(true, move |c| {
            repo::accept_page(c, &binding_id, cursor, &instance, &page, now)
        })
    }

    pub fn federation_note_link_event(
        &self,
        binding_id: String,
        kind: String,
        key: String,
        detail: serde_json::Value,
        now: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| {
            repo::note_link_event(c, &binding_id, &kind, &key, &detail, now)
        })
    }

    pub fn federation_open_intent(&self, new: NewFedLane) -> Result<(FedLane, bool), StorageError> {
        self.lane_job(true, move |c| repo::open_intent(c, &new))
    }

    pub fn federation_enqueue(
        &self,
        lane_id: String,
        op: NewOutbound,
    ) -> Result<(Outbound, bool), StorageError> {
        self.lane_job(true, move |c| repo::enqueue(c, &lane_id, &op))
    }

    pub fn federation_outbound(
        &self,
        binding_id: String,
        op_id: String,
    ) -> Result<Option<Outbound>, StorageError> {
        self.lane_job(false, move |c| repo::outbound(c, &binding_id, &op_id))
    }

    pub fn federation_next_ops(
        &self,
        binding_id: String,
        max: usize,
    ) -> Result<Vec<Outbound>, StorageError> {
        self.lane_job(false, move |c| repo::next_ops(c, &binding_id, max))
    }

    pub fn federation_mark_attempted(&self, id: i64) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| repo::mark_attempted(c, id))
    }

    pub fn federation_apply_answer(
        &self,
        id: i64,
        answer: OpAnswer,
        now: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| repo::apply_answer(c, id, &answer, now))
    }

    pub fn federated_lane(&self, lane_id: String) -> Result<Option<FedLane>, StorageError> {
        self.lane_job(false, move |c| repo::lane_by_id(c, &lane_id))
    }

    pub fn federated_lane_of_answer_operation(
        &self,
        lead: String,
        op_id: String,
    ) -> Result<Option<FedLane>, StorageError> {
        self.lane_job(false, move |c| repo::lane_of_operation(c, &lead, &op_id))
    }

    pub fn federated_lane_by_key(
        &self,
        lead: String,
        creation_key: String,
    ) -> Result<Option<FedLane>, StorageError> {
        self.lane_job(false, move |c| repo::lane_by_key(c, &lead, &creation_key))
    }

    pub fn federated_lane_by_remote(
        &self,
        binding_id: String,
        remote_lane_id: String,
    ) -> Result<Option<FedLane>, StorageError> {
        self.lane_job(false, move |c| {
            repo::lane_by_remote(c, &binding_id, &remote_lane_id)
        })
    }

    pub fn federated_live_lanes(&self, lead: String) -> Result<Vec<FedLane>, StorageError> {
        self.lane_job(false, move |c| repo::live_lanes_of_lead(c, &lead))
    }

    pub fn federated_execution(&self, lane: FedLane) -> Result<Execution, StorageError> {
        self.lane_job(false, move |c| repo::execution(c, &lane))
    }

    pub fn federation_apply_states(
        &self,
        binding_id: String,
        instance: String,
        head_seq: u64,
        views: Vec<StateView>,
        unknown: Vec<String>,
        now: i64,
    ) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| {
            repo::apply_states(c, &binding_id, &instance, head_seq, &views, &unknown, now)
        })
    }

    pub fn federation_states_targets(
        &self,
        binding_id: String,
        max: usize,
    ) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::states_targets(c, &binding_id, max))
    }

    pub fn federation_reconcile_questions(
        &self,
        binding_id: String,
        instance: String,
        questions: Vec<QuestionRead>,
    ) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| {
            repo::reconcile_questions(c, &binding_id, &instance, &questions)
        })
    }

    pub fn federated_pending_questions(
        &self,
        lead: String,
        after: Option<String>,
        limit: usize,
        max_bytes: usize,
        force_first: bool,
    ) -> Result<(Vec<serde_json::Value>, Option<String>), StorageError> {
        self.lane_job(false, move |c| {
            repo::pending_questions(c, &lead, after.as_deref(), limit, max_bytes, force_first)
        })
    }

    pub fn federated_question_group(
        &self,
        lead: String,
        group_id: String,
    ) -> Result<Option<QuestionGroup>, StorageError> {
        self.lane_job(false, move |c| repo::question_group(c, &lead, &group_id))
    }

    pub fn federation_notice(
        &self,
        notification_id: String,
    ) -> Result<Option<StoredNotice>, StorageError> {
        self.lane_job(false, move |c| repo::notice_of(c, &notification_id))
    }

    pub fn federation_notices(
        &self,
        binding_id: String,
    ) -> Result<Vec<StoredNotice>, StorageError> {
        self.lane_job(false, move |c| repo::notices(c, &binding_id))
    }

    pub fn claim_federation_delivery(
        &self,
        request: LaneClaimRequest,
    ) -> Result<FederationClaimResult, StorageError> {
        self.lane_job(true, move |c| outbox::claim(c, request))
    }

    pub fn validate_federation_claim(
        &self,
        claim: FederationDeliveryClaim,
        now: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(false, move |c| outbox::validate_claim(c, &claim, now))
    }

    pub fn federation_received_ids(
        &self,
        claim: FederationDeliveryClaim,
    ) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| outbox::receipt_ids(c, &claim))
    }

    pub fn accept_federation_delivery(
        &self,
        claim: FederationDeliveryClaim,
        write: SnapshotWrite,
        now: i64,
    ) -> Result<Option<SnapshotReceipt>, StorageError> {
        self.lane_job(true, move |c| {
            outbox::accept_delivery(c, &claim, write, now, false)
        })
    }

    pub fn ack_federation_delivery(
        &self,
        claim: FederationDeliveryClaim,
        now: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| outbox::ack(c, &claim, now))
    }

    pub fn nack_federation_delivery(
        &self,
        claim: FederationDeliveryClaim,
        reason: LaneDeliveryNack,
        now: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| outbox::nack(c, &claim, reason, now))
    }

    pub fn federation_inbox(
        &self,
        destination: String,
        after: String,
    ) -> Result<Vec<(String, serde_json::Value)>, StorageError> {
        self.lane_job(false, move |c| repo::inbox(c, &destination, &after))
    }

    pub fn pending_federation_delivery_destinations(
        &self,
        after: String,
    ) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::pending_destinations(c, &after))
    }
}
