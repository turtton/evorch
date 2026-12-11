//! Local side of core federation (ADR 0050) as the lead's tools and the link see it: where a new
//! lane goes, the operations the lead queues for a lane on a cluster, and the registered
//! clusters. Nothing here talks to a cluster; the link (`evorch-core`) does, from the operations
//! and notices kept in storage.
use crate::{AgentRuntime, RunId, lanes::LaneError};
use event_bus::LaneBrief;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use storage::federation_link::{FedLane, NewFedLane, NewOutbound, OpKind, Outbound};

/// The prefix of every lane id of a lane that runs on a cluster.
pub const FEDERATED_LANE_PREFIX: &str = storage::federation_link::FEDERATED_LANE_PREFIX;

#[must_use]
pub fn is_federated_lane_id(lane_id: &str) -> bool {
    lane_id.starts_with(FEDERATED_LANE_PREFIX)
}

/// The error of a lane tool that has no federated form.
#[must_use]
pub(crate) fn unsupported(lane_id: &str) -> Option<LaneError> {
    is_federated_lane_id(lane_id).then(|| {
        LaneError::new(
            "federation_unsupported",
            "this action is not available for a lane running on a cluster core",
        )
    })
}

#[derive(Default)]
pub(crate) struct FederationLinkRuntime {
    clusters: OnceLock<Vec<config::FederationCluster>>,
    wake: std::sync::Arc<tokio::sync::Notify>,
}

/// What `lane_open` decided.
pub(crate) enum FederationOpen {
    /// The lane is a local one; the caller continues with the ordinary path.
    Local,
    Remote(Value),
}

fn sha_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn fed_error(error: storage::StorageError) -> LaneError {
    match error {
        storage::StorageError::FederationRejected(code) => LaneError::new(code, code),
        other => other.into(),
    }
}

/// The registration a cluster stands for: what the user approved, never the workload's name.
#[must_use]
pub fn registration_of(cluster: &config::FederationCluster) -> (String, String) {
    match cluster.kind {
        config::FederationClusterKind::Kubectl => (
            cluster.kube_context.clone().unwrap_or_default(),
            cluster.namespace.clone().unwrap_or_default(),
        ),
        config::FederationClusterKind::Local => ("local".to_owned(), cluster.name.clone()),
    }
}

fn same_path(a: &str, b: &std::path::Path) -> bool {
    let a = std::path::Path::new(a);
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

impl AgentRuntime {
    /// Installs the registered clusters. The first call wins.
    pub fn set_federation_clusters(&self, clusters: Vec<config::FederationCluster>) {
        let _ = self.shared.lanes.federation.clusters.set(clusters);
    }

    #[must_use]
    pub fn federation_clusters(&self) -> &[config::FederationCluster] {
        self.shared
            .lanes
            .federation
            .clusters
            .get()
            .map_or(&[], Vec::as_slice)
    }

    /// Asks the link for another round now.
    pub fn federation_wake(&self) {
        self.shared.lanes.federation.wake.notify_one();
    }

    /// What the link waits on between rounds.
    #[must_use]
    pub fn federation_wake_handle(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.shared.lanes.federation.wake.clone()
    }

    /// Whether a link has anything left to do; a core that has is not idle.
    #[must_use]
    pub fn federation_has_work(&self) -> bool {
        !self.federation_clusters().is_empty()
            && self
                .federation_storage()
                .and_then(|s| s.federation_any_work().map_err(fed_error))
                .unwrap_or(false)
    }

    /// Hand the notices the link has accepted to the lead's conversation.
    pub async fn federation_present(&self) {
        if let Err(error) = self.drive_pending_lane_deliveries().await {
            self.lane_delivery_diagnostic(None, "lane_delivery_failed", &error.to_string());
        }
    }

    /// # Errors
    /// The ledger is not configured.
    pub fn federation_storage(&self) -> Result<storage::StorageHandle, LaneError> {
        self.shared
            .run_store
            .get()
            .map(|store| store.handle.clone())
            .ok_or_else(|| LaneError::new("storage_unavailable", "lane ledger is not configured"))
    }

    /// The cluster that is the default target of the project, and the project's id there. The
    /// default is read when a lane is first opened, so a new thread inherits it with no step by
    /// the user.
    fn federation_target(
        &self,
        project_root: Option<&std::path::Path>,
    ) -> Option<(&config::FederationCluster, String)> {
        let root = project_root?;
        self.federation_clusters().iter().find_map(|cluster| {
            cluster
                .projects
                .iter()
                .find(|project| project.default && same_path(&project.local, root))
                .map(|project| (cluster, project.remote.clone()))
        })
    }

    fn federated_lead_lane(&self, caller: RunId, lane_id: &str) -> Result<FedLane, LaneError> {
        let (lead, _) = self.lane_lead(caller)?;
        let lane = self
            .federation_storage()?
            .federated_lane(lane_id.to_owned())
            .map_err(fed_error)?
            .filter(|lane| lane.lead_thread_id == lead)
            .ok_or_else(|| {
                LaneError::new("lane_unavailable", "no such lane is managed by this lead")
            })?;
        Ok(lane)
    }

    fn execution_json(&self, lane: &FedLane) -> Result<Value, LaneError> {
        let execution = self
            .federation_storage()?
            .federated_execution(lane.clone())
            .map_err(fed_error)?;
        serde_json::to_value(execution).map_err(|e| LaneError::new("storage_unavailable", e))
    }

    /// Resolve a `lane_open` before anything else: an intent that already exists (here or on a
    /// cluster) answers by itself and is never moved to another target; only a new one is
    /// placed. Local and remote openings share the one launch gate, so two first requests for
    /// one key cannot both create a lane.
    pub(crate) fn federation_open(
        &self,
        caller: RunId,
        key: &str,
        brief: &LaneBrief,
        has_plan: bool,
        allow_new: bool,
    ) -> Result<FederationOpen, LaneError> {
        let _manual = self
            .shared
            .quiesce
            .manual_launch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.require_manual_resume_open()
            .map_err(|e| LaneError::new("restart_busy", e.to_string()))?;
        let (lead, config) = self.lane_lead(caller)?;
        let store = self.shared.run_store.get().ok_or_else(|| {
            LaneError::new("storage_unavailable", "lane ledger is not configured")
        })?;
        let brief_json =
            serde_json::to_string(brief).map_err(|e| LaneError::new("invalid_brief", e))?;
        let root = config.project_root.clone();
        let hash = sha_hex(
            &json!([
                brief_json,
                root.as_ref().map(|p| p.to_string_lossy().into_owned())
            ])
            .to_string(),
        );
        if let Some(lane) = store
            .handle
            .federated_lane_by_key(lead.clone(), key.to_owned())
            .map_err(fed_error)?
        {
            if lane.request_hash != hash {
                return Err(LaneError::new(
                    "lane_conflict",
                    "this creation key opened a different request",
                ));
            }
            return Ok(FederationOpen::Remote(self.opened_json(&lane, false)?));
        }
        if store.handle.lane_by_creation_key(&lead, key)?.is_some() {
            return Ok(FederationOpen::Local);
        }
        // A new lane the caller may not open now is left to the ordinary path, which refuses it
        // the same way for a lane of either kind.
        let Some((cluster, remote_project)) = self
            .federation_target(root.as_deref())
            .filter(|_| allow_new)
        else {
            return Ok(FederationOpen::Local);
        };
        if has_plan {
            return Err(LaneError::new(
                "federation_requires_unplanned_lane",
                "a lane on a cluster core cannot follow a plan leaf; open it without plan_task_id",
            ));
        }
        if !brief.report_policy.is_managed() {
            return Err(LaneError::new(
                "federation_requires_managed",
                "a lane on a cluster core must report to its lead (attached or summary)",
            ));
        }
        let (context, namespace) = registration_of(cluster);
        let binding = store
            .handle
            .federation_ensure_binding(cluster.name.clone(), context, namespace)
            .map_err(fed_error)?;
        let lane_id = format!(
            "{FEDERATED_LANE_PREFIX}{}",
            &sha_hex(&format!("{lead}\0{key}"))[..24]
        );
        let (lane, created) = store
            .handle
            .federation_open_intent(NewFedLane {
                lane_id,
                lead_thread_id: lead,
                creation_key: key.to_owned(),
                request_hash: hash,
                binding_id: binding,
                remote_project_id: remote_project.clone(),
                policy: brief.report_policy.as_str().to_owned(),
                objective_preview: brief.objective.chars().take(200).collect(),
                open_payload_json:
                    json!({"remote_project_id": remote_project, "brief_json": brief_json})
                        .to_string(),
                at_ns: self.lane_activity_time(),
            })
            .map_err(fed_error)?;
        self.federation_wake();
        Ok(FederationOpen::Remote(self.opened_json(&lane, created)?))
    }

    fn opened_json(&self, lane: &FedLane, created: bool) -> Result<Value, LaneError> {
        Ok(json!({
            "lane_id": lane.lane_id,
            "policy": lane.policy,
            "created": created,
            "started": false,
            "execution": self.execution_json(lane)?,
        }))
    }

    /// The queued operation as the tool answers it. An operation the cluster already answered
    /// returns that answer; one it has not yet answered is `queued`.
    fn queued_json(&self, lane: &FedLane, op: &Outbound) -> Result<Value, LaneError> {
        let execution = self.execution_json(lane)?;
        // A stopped binding sends nothing again: what never left is not sent, not still waiting.
        let stopped = !execution["halted"].is_null();
        let status = match op.state.as_str() {
            "done" => "accepted",
            "rejected" => "rejected",
            "unknown" => "unknown",
            _ if stopped => "not_sent",
            _ => "queued",
        };
        let mut body = json!({
            "lane_id": lane.lane_id,
            "status": status,
            "operation_id": op.op_id,
            "execution": execution,
        });
        if let Some(result) = op
            .result_json
            .as_deref()
            .and_then(|r| serde_json::from_str::<Value>(r).ok())
        {
            body["result"] = result;
        }
        Ok(body)
    }

    fn queue(
        &self,
        lane: &FedLane,
        op_id: String,
        kind: OpKind,
        payload: &Value,
    ) -> Result<Value, LaneError> {
        let payload_json = payload.to_string();
        let (op, created) = self
            .federation_storage()?
            .federation_enqueue(
                lane.lane_id.clone(),
                NewOutbound {
                    op_id,
                    lane_id: lane.lane_id.clone(),
                    kind,
                    request_hash: sha_hex(&json!([kind.as_str(), payload_json]).to_string()),
                    payload_json,
                    at_ns: self.lane_activity_time(),
                },
            )
            .map_err(fed_error)?;
        if created {
            self.federation_wake();
        }
        let current = self.federated_lead_lane_unchecked(&lane.lane_id)?;
        self.queued_json(&current, &op)
    }

    fn federated_lead_lane_unchecked(&self, lane_id: &str) -> Result<FedLane, LaneError> {
        self.federation_storage()?
            .federated_lane(lane_id.to_owned())
            .map_err(fed_error)?
            .ok_or_else(|| LaneError::new("lane_unavailable", "no such lane"))
    }

    /// `lane_send` to a lane on a cluster: queued durably, applied by the cluster at most once.
    pub(crate) fn federation_send(
        &self,
        caller: RunId,
        lane_id: &str,
        operation_id: &str,
        message: &str,
        expected_management_revision: u64,
        expected_brief_revision: u64,
    ) -> Result<Value, LaneError> {
        let lane = self.federated_lead_lane(caller, lane_id)?;
        self.queue(
            &lane,
            format!("{operation_id}:{lane_id}"),
            OpKind::Send,
            &json!({
                "message": message,
                "expected_management_revision": expected_management_revision,
                "expected_brief_revision": expected_brief_revision,
            }),
        )
    }

    /// `lane_close` for a lane on a cluster. The lane changes only when the cluster's terminal
    /// record is accepted, never because the close was queued.
    pub(crate) fn federation_close(
        &self,
        caller: RunId,
        request: &crate::lane_close::LaneCloseRequest,
    ) -> Result<Value, LaneError> {
        if request.verification_id.is_some() {
            return Err(LaneError::new(
                "federation_unsupported",
                "a Reviewer record cannot be attached to a lane running on a cluster core",
            ));
        }
        let lane = self.federated_lead_lane(caller, &request.lane_id)?;
        self.queue(
            &lane,
            format!(
                "close:{}:{}:{}:{}",
                request.lane_id,
                request.ready_seq,
                request.expected_management_revision,
                request.expected_request_revision
            ),
            OpKind::Close,
            &json!({
                "ready_seq": request.ready_seq,
                "expected_management_revision": request.expected_management_revision,
                "expected_request_revision": request.expected_request_revision,
                "note": request.note,
            }),
        )
    }

    /// `lane_answer` for a question group the cluster holds for this lead. `None` means the
    /// group is not a federated one.
    pub(crate) fn federation_answer(
        &self,
        caller: RunId,
        group_id: &str,
        operation_id: &str,
        management_revision: u64,
        routing_revision: u64,
        decision: &Value,
    ) -> Result<Option<Value>, LaneError> {
        let (lead, _) = self.lane_lead(caller)?;
        let storage = self.federation_storage()?;
        let payload = json!({
            "group_id": group_id,
            "management_revision": management_revision,
            "routing_revision": routing_revision,
            "decision": decision,
        });
        // The same operation asked for again is the same operation, whether or not the cluster
        // has answered it by now: the stored one is checked before the group is looked for.
        let (lane, ids): (FedLane, Vec<String>) = if let Some(lane) = storage
            .federated_lane_of_answer_operation(lead.clone(), operation_id.to_owned())
            .map_err(fed_error)?
        {
            let ids = decision["answers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["question_id"].as_str().map(str::to_owned))
                .collect();
            (lane, ids)
        } else {
            let Some((lane, members)) = storage
                .federated_question_group(lead, group_id.to_owned())
                .map_err(fed_error)?
            else {
                return Ok(None);
            };
            (lane, members.into_iter().map(|(id, _)| id).collect())
        };
        let mut body = self.queue(&lane, operation_id.to_owned(), OpKind::Answer, &payload)?;
        body["questions"] = json!(ids);
        if body["status"] == "queued" {
            body["delivery"] = json!(
                "Queued durably. The cluster resolves the group atomically and the lane resumes there; status stays queued until the cluster has answered."
            );
        }
        Ok(Some(body))
    }
}
