//! The cluster side of core federation (ADR 0050) as the runtime performs it: a peer's lanes
//! start, restart and recover through the same path as a local lane, so the sandbox and
//! provider gates (ADR 0021, ADR 0048) apply unchanged. A start the cluster refuses for good is
//! recorded with the lane (and told to the peer through the journal); one that may succeed
//! later is held and retried like any unstarted lane.
use super::{LaneError, StartSeed};
use crate::{AgentRuntime, RunId, RuntimeError};
use event_bus::LaneBrief;
use storage::federation::{
    FederatedAnswer, FederatedClose, FederatedInstruction, FederatedOpen, JournalPage,
    LaneStatesPage, OpContext, OpOutcome, PeerRegistration,
};
use storage::lanes::{LaneRecord, NewLane};

/// An `open_lane` request, resolved against the cluster's projects by the host.
pub struct FederationOpenRequest {
    pub context: OpContext,
    pub local_lane_id: String,
    pub project_id: String,
    pub project_root: std::path::PathBuf,
    pub brief: LaneBrief,
}

fn federation_error(error: storage::StorageError) -> LaneError {
    match error {
        storage::StorageError::FederationRejected(code) => LaneError::new(code, code),
        other => other.into(),
    }
}

/// A lane opened by a peer has the peer's proxy thread as its origin.
pub(super) fn is_federated(lane: &LaneRecord) -> bool {
    lane.origin_thread_id.starts_with("fed-proxy-")
}

impl AgentRuntime {
    fn federation_store(&self) -> Result<&crate::run_store::RunStore, LaneError> {
        self.shared
            .run_store
            .get()
            .ok_or_else(|| LaneError::new("storage_unavailable", "lane ledger is not configured"))
    }

    pub fn federation_register_peer(&self, peer_id: &str) -> Result<PeerRegistration, LaneError> {
        self.federation_store()?
            .handle
            .federation_register_peer(peer_id.to_owned(), crate::run_store::review_time_ns())
            .map_err(federation_error)
    }

    pub fn federation_fetch_journal(
        &self,
        peer_id: &str,
        expected_instance: &str,
        after_seq: u64,
        max_rows: u32,
        max_bytes: u32,
    ) -> Result<JournalPage, LaneError> {
        self.federation_store()?
            .handle
            .federation_fetch_journal(
                peer_id.to_owned(),
                expected_instance.to_owned(),
                after_seq,
                max_rows,
                max_bytes,
            )
            .map_err(federation_error)
    }

    pub fn federation_lane_states(
        &self,
        peer_id: &str,
        expected_instance: &str,
        remote_lane_ids: Vec<String>,
        max_bytes: u32,
    ) -> Result<LaneStatesPage, LaneError> {
        self.federation_store()?
            .handle
            .federation_lane_states(
                peer_id.to_owned(),
                expected_instance.to_owned(),
                remote_lane_ids,
                max_bytes,
            )
            .map_err(federation_error)
    }

    pub fn federation_lead_questions(
        &self,
        peer_id: &str,
        expected_instance: &str,
        cursor: Option<storage::lane_delivery::LaneQuestionCursor>,
    ) -> Result<storage::lane_delivery::LaneQuestionPage, LaneError> {
        self.federation_store()?
            .handle
            .federation_lead_questions(peer_id.to_owned(), expected_instance.to_owned(), cursor)
            .map_err(federation_error)
    }

    /// Open a lane for a peer and start its root. The lane, its relationship and the receipt
    /// commit together before anything starts; a crash after that is recovered by the startup
    /// scan like any unstarted lane.
    pub fn federation_open_lane(
        &self,
        request: FederationOpenRequest,
    ) -> Result<OpOutcome, LaneError> {
        let _manual = self
            .shared
            .quiesce
            .manual_launch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.require_manual_resume_open()
            .map_err(|e| LaneError::new("restart_busy", e.to_string()))?;
        request
            .brief
            .validate()
            .map_err(|e| LaneError::new("invalid_brief", e))?;
        let store = self.federation_store()?;
        let run_id = self.shared.run_ids.next();
        let seed = StartSeed {
            run_id,
            project_root: Some(request.project_root.clone()),
        };
        let title = crate::thread_title::fallback_title(&request.brief.objective);
        let peer = request.context.peer_id.clone();
        let opened = store
            .handle
            .federation_open_lane(FederatedOpen {
                lane: NewLane {
                    lane_id: format!("lane-{run_id}"),
                    thread_id: format!("lane-thread-{run_id}"),
                    origin_thread_id: storage::federation::proxy_thread_id(&peer),
                    origin_run_id: storage::federation::external_run_id(&peer),
                    creation_key: request.context.op_id.clone(),
                    brief: request.brief,
                    start_seed: serde_json::to_string(&seed)
                        .map_err(|e| LaneError::new("invalid_brief", e))?,
                    project_id: Some(request.project_id),
                    project_root: Some(request.project_root.to_string_lossy().into_owned()),
                    title: Some(title),
                    at_ns: request.context.at_ns,
                },
                context: request.context,
                local_lane_id: request.local_lane_id,
            })
            .map_err(federation_error)?;
        if let Some(lane) = &opened.lane
            && opened.outcome.applied
            && !lane.is_started()
        {
            // Held, not failed: a start that cannot happen yet is retried by the recovery scan,
            // and one the cluster refuses for good is recorded by `watch_federated_start`.
            if let Err(error) = self.start_lane_intent(lane) {
                self.federated_start_error(lane, &error);
            }
        }
        Ok(opened.outcome)
    }

    /// A start that failed synchronously. A refusal that will not change blocks the intent and
    /// reaches the peer in the same commit; anything else leaves the lane for the next scan.
    pub(super) fn federated_start_error(&self, lane: &LaneRecord, error: &LaneError) {
        if error.code == "lane_creation_denied" {
            self.block_federated_start(&lane.lane_id, &error.message);
        } else {
            tracing::warn!(lane_id = %lane.lane_id, code = error.code, "federated lane start held: {}", error.message);
        }
    }

    fn block_federated_start(&self, lane_id: &str, reason: &str) {
        let Some(store) = self.shared.run_store.get() else {
            return;
        };
        if let Err(error) =
            store
                .handle
                .block_lane_start(lane_id, reason, crate::run_store::review_time_ns())
        {
            tracing::warn!(%lane_id, %error, "federated lane start refusal was not recorded");
            return;
        }
        self.sync_lane_plan(lane_id);
    }

    /// Provider admission is asynchronous: its refusal arrives after the start was scheduled.
    /// A refusal that is not a stop, a restart or an interruption is final for this intent.
    pub(super) fn watch_federated_start(&self, lane_id: String, run_id: RunId) {
        let weak = self.downgrade();
        tokio::spawn(async move {
            let Some(runtime) = weak.upgrade() else {
                return;
            };
            let result = runtime.wait_admission(run_id).await;
            drop(runtime);
            let Err(error) = result else {
                return;
            };
            let transient = matches!(
                &error,
                RuntimeError::RunTerminated { .. } | RuntimeError::RestartBusy
            ) || matches!(&error, RuntimeError::Model { reason } if reason == "provider admission was interrupted");
            if transient {
                return;
            }
            if let Some(runtime) = weak.upgrade() {
                runtime.block_federated_start(
                    &lane_id,
                    &format!("provider admission refused: {error}"),
                );
            }
        });
    }

    pub fn federation_send_instruction(
        &self,
        request: FederatedInstruction,
    ) -> Result<OpOutcome, LaneError> {
        let store = self.federation_store()?;
        let lane_id = request.remote_lane_id.clone();
        // Same lock order as local instructions, question resolution and restore.
        let completion = store
            .restore_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let outcome = store
            .handle
            .federation_send_instruction(request)
            .map_err(federation_error)?;
        drop(completion);
        if outcome.applied
            && let Ok(Some(lane)) = store.handle.lane(&lane_id)
        {
            self.sync_lane_plan(&lane_id);
            self.schedule_lane_deliveries(&lane.thread_id);
        }
        Ok(outcome)
    }

    pub fn federation_close_lane(&self, request: FederatedClose) -> Result<OpOutcome, LaneError> {
        let store = self.federation_store()?;
        let lane_id = request.remote_lane_id.clone();
        let _manual = self
            .shared
            .quiesce
            .manual_launch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.require_manual_resume_open()
            .map_err(|e| LaneError::new("restart_busy", e.to_string()))?;
        let (outcome, effects) = store
            .handle
            .federation_close_lane(request)
            .map_err(federation_error)?;
        if let Some(result) = &effects.closed {
            self.announce_lane_closed(store, result);
            self.sync_lane_plan(&lane_id);
        }
        self.announce_cancelled_reminders(effects.cancelled);
        Ok(outcome)
    }

    /// Resolve a whole question group as the peer's lead. The commit answers or routes every
    /// member atomically; the steps after it are the local lead's (`lane_answer`), so a live
    /// requester resumes and a stopped one is restored. A retry whose result was stored runs
    /// them again, which is harmless and covers a crash between the commit and these steps.
    pub fn federation_answer_group(
        &self,
        request: FederatedAnswer,
    ) -> Result<OpOutcome, LaneError> {
        let store = self.federation_store()?;
        let group_id = request.group_id.clone();
        let answered = matches!(
            request.decision,
            storage::federation::FederatedDecision::Answer(_)
        );
        let completion = store
            .restore_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (outcome, effects) = store
            .handle
            .federation_answer_group(request)
            .map_err(federation_error)?;
        drop(completion);
        if !outcome.applied {
            return Ok(outcome);
        }
        let (questions, requester) = if outcome.replayed {
            let questions = store.user_question_group(&group_id)?.unwrap_or_default();
            let requester = match questions.first() {
                Some(first) => store
                    .handle
                    .lane_question_routing(first.id.clone())?
                    .map(|route| route.requester.thread_id),
                None => None,
            };
            (questions, requester)
        } else {
            (effects.questions, effects.requester_thread)
        };
        if let Some(requester) = requester {
            self.publish_lane_question_group(&questions, answered, &requester);
        }
        Ok(outcome)
    }
}

impl AgentRuntime {
    /// The fence alone, for a request the host refuses before it reaches an effect.
    pub fn federation_fence(
        &self,
        peer_id: &str,
        expected_instance: &str,
    ) -> Result<(), LaneError> {
        self.federation_store()?
            .handle
            .federation_require_peer(peer_id.to_owned(), expected_instance.to_owned())
            .map_err(federation_error)
    }
}
