//! Runtime management ingress. These trusted contexts are never decoded from JSON.
//! Hosts authenticate human input and hold their sidebar/family lock across reattach
//! and projection save. Management does not change execution authority or wake runs.
//!
//! Human ingress uses the delivery runtime (the same RunStore and restore gate).
//! The trusted host family binding and storage revisions fence mutations.
use crate::{AgentRuntime, RunId, lanes::LaneError};
use event_bus::{Event, ToolEvent};
use storage::lane_management::LaneManagementActor;
pub use storage::lane_management::{
    LaneAttachGuard, LaneManagementAction, LaneManagementRequest, LaneManagementResult,
    LaneMoveFence, ManagedLanePolicy,
};

/// What a person needs to know about a lane's lead to move the lane away from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeadExecution {
    /// Running, waiting, pending, or not known to have stopped.
    Live,
    /// Done, failed or stopped, or gone; moving away from it needs no confirmation.
    Stopped,
    /// A remote (federated) lead, which cannot be moved here.
    Remote,
}

/// Assertion by an authenticated host ingress, not model/client supplied data.
#[derive(Debug, Clone, Copy)]
pub struct LaneHumanContext;

/// Dispatcher supplies the actual caller, never a model-supplied run ID.
#[derive(Debug, Clone, Copy)]
pub enum LaneManagementContext {
    User(LaneHumanContext),
    Run(RunId),
}

#[derive(Debug, serde::Serialize)]
pub struct LaneManagementOutcome {
    /// Original commit snapshot on replay. Never project this over a newer revision.
    pub operation: LaneManagementResult,
    /// Fresh ledger observation, which may be newer than operation.lane.
    pub current_lane: Option<storage::lanes::LaneRecord>,
    /// Commit succeeded but a post-commit read/notification needs repair/re-query.
    pub refresh_pending: bool,
}

fn management_error(error: storage::StorageError) -> LaneError {
    match error {
        storage::StorageError::LaneManagement(reason) => {
            LaneError::new(reason.as_str(), reason.as_str())
        }
        other => other.into(),
    }
}

impl AgentRuntime {
    pub fn set_lane_policy(
        &self,
        context: LaneManagementContext,
        request: LaneManagementRequest,
    ) -> Result<LaneManagementOutcome, LaneError> {
        if !matches!(request.action, LaneManagementAction::SetPolicy { .. }) {
            return Err(LaneError::new("invalid_input", "expected SetPolicy"));
        }
        self.manage_lane(context, request, None)
    }

    pub fn detach_lane(
        &self,
        context: LaneManagementContext,
        request: LaneManagementRequest,
    ) -> Result<LaneManagementOutcome, LaneError> {
        if !matches!(request.action, LaneManagementAction::Detach) {
            return Err(LaneError::new("invalid_input", "expected Detach"));
        }
        self.manage_lane(context, request, None)
    }

    /// Only authenticated human ingress; guard is the authoritative family state
    /// checked under the host lock (including its expected family revision).
    /// Storage revalidates project, current target root, pin/archive and lane CAS.
    /// Host must save the *current* pending projection, then ACK that revision.
    pub fn reattach_lane(
        &self,
        human: LaneHumanContext,
        request: LaneManagementRequest,
        host_guard: LaneAttachGuard,
    ) -> Result<LaneManagementOutcome, LaneError> {
        if !matches!(request.action, LaneManagementAction::Reattach { .. }) {
            return Err(LaneError::new("invalid_input", "expected Reattach"));
        }
        self.manage_lane(
            LaneManagementContext::User(human),
            request,
            Some(host_guard),
        )
    }

    /// Only authenticated human ingress. The lead is judged, and the move committed, under the
    /// manual-launch and restore gates, so a lead that starts in between is seen.
    pub fn move_lane(
        &self,
        human: LaneHumanContext,
        request: LaneManagementRequest,
    ) -> Result<LaneManagementOutcome, LaneError> {
        if !matches!(request.action, LaneManagementAction::Move { .. }) {
            return Err(LaneError::new("invalid_input", "expected Move"));
        }
        self.manage_lane(LaneManagementContext::User(human), request, None)
    }

    /// Whether `lead_thread` is running or waiting, stopped, or remote, as a person looking at
    /// the lane would see it. Advisory: a move is judged again, under its gates, at commit.
    pub fn lane_lead_execution(&self, lead_thread: &str) -> Result<LeadExecution, LaneError> {
        let store = self.shared.run_store.get().ok_or_else(|| {
            LaneError::new("storage_unavailable", "lane ledger is not configured")
        })?;
        Ok(self.lead_execution_of(store, lead_thread)?.0)
    }

    /// The execution state of a lead and its current root run, from the live registry first
    /// and the saved record otherwise. What cannot be shown to have stopped counts as live.
    fn lead_execution_of(
        &self,
        store: &crate::RunStore,
        lead_thread: &str,
    ) -> Result<(LeadExecution, Option<String>), LaneError> {
        if lead_thread.starts_with("fed-proxy-") {
            return Ok((LeadExecution::Remote, None));
        }
        let unavailable =
            |e: storage::StorageError| LaneError::new("storage_unavailable", e.to_string());
        let Some(root) = store
            .thread(lead_thread)
            .map_err(unavailable)?
            .and_then(|thread| thread.root_run_id)
        else {
            return Ok((LeadExecution::Stopped, None));
        };
        let Ok(run) = root.parse::<RunId>() else {
            return Ok((LeadExecution::Live, Some(root)));
        };
        if self.deny_deleted_run(&root).is_err() {
            return Ok((LeadExecution::Stopped, Some(root)));
        }
        use event_bus::AgentRunPhase;
        let execution = match self.inspect_agent(run) {
            Ok(inspection) => match inspection.phase {
                AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting => {
                    LeadExecution::Live
                }
                _ => LeadExecution::Stopped,
            },
            // Not in the registry: the saved record says how it ended. A record that is
            // missing, or one of a run that never reached an end, is not shown to have stopped.
            Err(_) => match store.restore_record(run).map_err(unavailable)? {
                Some(record)
                    if !matches!(
                        record.terminal_phase.to_ascii_lowercase().as_str(),
                        "pending" | "running" | "waiting"
                    ) =>
                {
                    LeadExecution::Stopped
                }
                _ => LeadExecution::Live,
            },
        };
        Ok((execution, Some(root)))
    }

    fn manage_lane(
        &self,
        context: LaneManagementContext,
        request: LaneManagementRequest,
        attach_guard: Option<LaneAttachGuard>,
    ) -> Result<LaneManagementOutcome, LaneError> {
        self.manage_lane_inner(context, request, attach_guard)
    }

    /// Trusted human ingress only; the family guard is never client-supplied.
    pub fn manage_lane_from_host(
        &self,
        _: LaneHumanContext,
        request: LaneManagementRequest,
        attach_guard: Option<LaneAttachGuard>,
    ) -> Result<LaneManagementOutcome, LaneError> {
        self.manage_lane_inner(
            LaneManagementContext::User(LaneHumanContext),
            request,
            attach_guard,
        )
    }

    /// The authenticated lead for a model-callable lane operation: live, a lane-external
    /// root Orchestrator, and the thread's durable current root. The caller holds the
    /// restore gate; the storage transaction re-validates the same facts.
    pub(crate) fn lane_lead_actor(
        &self,
        store: &crate::RunStore,
        caller: RunId,
    ) -> Result<(LaneManagementActor, crate::RunConfig), LaneError> {
        if !self.inspect_agent(caller).is_ok_and(|r| {
            matches!(
                r.phase,
                event_bus::AgentRunPhase::Pending
                    | event_bus::AgentRunPhase::Running
                    | event_bus::AgentRunPhase::Waiting
            )
        }) {
            return Err(LaneError::new("not_current_lead", "caller is not live"));
        }
        let (thread, config) = self
            .lane_lead(caller)
            .map_err(|e| LaneError::new("not_current_lead", e))?;
        if store
            .thread(&thread)?
            .and_then(|t| t.root_run_id)
            .as_deref()
            != Some(&caller.to_string())
        {
            return Err(LaneError::new(
                "not_current_lead",
                "caller is not the current root",
            ));
        }
        Ok((
            LaneManagementActor::Lead {
                thread_id: thread,
                root_run_id: caller.to_string(),
            },
            config,
        ))
    }

    pub(crate) fn manage_lane_inner(
        &self,
        context: LaneManagementContext,
        request: LaneManagementRequest,
        attach_guard: Option<LaneAttachGuard>,
    ) -> Result<LaneManagementOutcome, LaneError> {
        // Giving a lane a lead is a person's act: no run, whatever it claims, reaches storage.
        if matches!(context, LaneManagementContext::Run(_))
            && matches!(
                request.action,
                LaneManagementAction::Move { .. } | LaneManagementAction::Reattach { .. }
            )
        {
            return Err(LaneError::new(
                "human_action_required",
                "only a person can give a lane a lead",
            ));
        }
        let _manual = self
            .shared
            .quiesce
            .manual_launch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.require_manual_resume_open()
            .map_err(|e| LaneError::new("restart_busy", e.to_string()))?;
        let store = self.shared.run_store.get().ok_or_else(|| {
            LaneError::new("storage_unavailable", "lane ledger is not configured")
        })?;
        // Serialize with question resolution and restore.
        let completion = store
            .restore_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let actor = match context {
            LaneManagementContext::User(_) => LaneManagementActor::User,
            LaneManagementContext::Run(caller) => self.lane_lead_actor(store, caller)?.0,
        };
        let gives_a_lead = matches!(
            request.action,
            LaneManagementAction::Move { .. } | LaneManagementAction::Reattach { .. }
        );
        let now = crate::run_store::review_time_ns();
        let operation = if matches!(request.action, LaneManagementAction::Move { .. }) {
            let lane = store
                .handle
                .lane(&request.lane_id)
                .map_err(management_error)?
                .ok_or_else(|| {
                    management_error(storage::StorageError::LaneNotFound {
                        lane_id: request.lane_id.clone(),
                    })
                })?;
            // The old lead is read and the move committed under the same gates. A lane that
            // has no managing lead gets an empty fence: storage replays a move it already
            // committed and refuses any other.
            let fence = match lane
                .lead_thread_id
                .clone()
                .filter(|_| lane.policy.is_managed())
            {
                Some(old_lead) => {
                    let (execution, root) = self.lead_execution_of(store, &old_lead)?;
                    LaneMoveFence {
                        old_lead_thread_id: old_lead,
                        old_lead_root_run_id: root,
                        lead_live: execution == LeadExecution::Live,
                    }
                }
                None => LaneMoveFence {
                    old_lead_thread_id: String::new(),
                    old_lead_root_run_id: None,
                    lead_live: false,
                },
            };
            store
                .handle
                .apply_lane_move_transition(request, actor, attach_guard, fence, now)
                .map_err(management_error)?
        } else {
            store
                .handle
                .apply_lane_management_transition(request, actor, attach_guard, now)
                .map_err(management_error)?
        };
        // Do not turn a committed mutation into a retryable write failure. Pending
        // projections are durable; a lost event is repaired by re-reading the ledger.
        let current_lane = store.handle.lane(&operation.lane.lane_id).ok().flatten();
        let mut refresh_pending = current_lane.is_none();
        let questions = store.with_database(|db| db.pending_user_questions());
        match questions {
            Ok(questions) => {
                for question in questions {
                    match store.handle.lane_question_routing(question.id.clone()) {
                        Ok(Some(route)) if route.lane_id == operation.lane.lane_id => {
                            self.shared
                                .bus
                                .emit(Event::new(ToolEvent::UserQuestionUpdated { question }));
                        }
                        Err(_) => refresh_pending = true,
                        _ => {}
                    }
                }
            }
            Err(_) => refresh_pending = true,
        }
        self.shared
            .question_version
            .send_modify(|v| *v = v.wrapping_add(1));
        drop(completion);
        self.sync_lane_plan(&operation.lane.lane_id);
        // The new lead of a lane that was just given one finds its notices (the hand-over,
        // the questions that are now its to answer), and a lead told of a withdrawal finds
        // that notice. The old lead is told nothing. Only a committed operation of its own
        // schedules: a replay did not create anything new.
        if let Some(lead) = lead_to_schedule(
            operation.lane.lead_thread_id.as_deref(),
            operation.changed,
            operation.replayed,
            gives_a_lead,
            operation.local_withdrawal_notice,
        ) {
            self.schedule_lane_deliveries(lead);
        }
        // Otherwise a UI re-query hint only: no mailbox, conversation input, delivery
        // scheduling, progress signal, Stop reset, admission, or automatic wake.
        self.lane_state_changed(
            &operation.lane.thread_id,
            event_bus::DiagnosticSeverity::Info,
            "lane_management_changed",
            "re-query current lane management and pending projections",
        );
        Ok(LaneManagementOutcome {
            operation,
            current_lane,
            refresh_pending,
        })
    }
}

/// The lead whose deliveries a committed management operation has something new for: only a
/// change made by this call, that gave a lead or wrote it a notice.
fn lead_to_schedule(
    lead: Option<&str>,
    changed: bool,
    replayed: bool,
    gives_a_lead: bool,
    local_withdrawal_notice: bool,
) -> Option<&str> {
    lead.filter(|_| changed && !replayed && (gives_a_lead || local_withdrawal_notice))
}

#[cfg(test)]
mod tests;
