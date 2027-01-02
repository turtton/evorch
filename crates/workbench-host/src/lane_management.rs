//! Human management adapter shared by desktop and core. No client/GUI crate is
//! needed: SQL owns membership; the sidebar lock fences independent-family edits.
use crate::CommandHost;
use runtime::{AgentRuntime, lane_management as rt};
use std::path::{Path, PathBuf};
use storage::lanes::LaneRecord;
use workbench_protocol::{
    commands::{CommandDisposition, CommandReply, CommandResult},
    envelope::{Actor, Provenance},
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    ids::ThreadId,
    lane_management as wire,
    namespaces::LanesResult,
    wire::Revision,
};

/// Install with the SAME runtime clone used by this host's delivery worker.
#[derive(Clone)]
pub struct HumanLaneManagement {
    runtime: AgentRuntime,
}
impl HumanLaneManagement {
    pub fn new(runtime: AgentRuntime) -> Self {
        Self { runtime }
    }
    /// A human ends a lane's ledger entry (ADR 0044): `human_closed`, or `discarded` when
    /// the request says so. Only the ledger changes: no run is stopped, no thread or
    /// worktree deleted, and the lane stays attached.
    ///
    /// The actor must be a human, and the record names the surface and client of
    /// `provenance`, which the host authenticated. Whatever the request says about them is
    /// overwritten, so a caller cannot choose who the ledger says decided.
    pub fn close_lane_as(
        &self,
        mut request: runtime::lane_close::HumanLaneCloseRequest,
        provenance: &Provenance,
    ) -> Result<event_bus::lane::LaneCloseResult, WorkbenchError> {
        provenance
            .validate()
            .map_err(|_| failure("human_action_required"))?;
        if provenance.actor != Actor::Human {
            return Err(failure("human_action_required"));
        }
        request.surface = serde_json::to_value(provenance.surface)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".into());
        request.client_id = provenance.client_id.as_ref().map(|c| c.as_str().to_owned());
        self.close_lane(request)
    }
    fn close_lane(
        &self,
        request: runtime::lane_close::HumanLaneCloseRequest,
    ) -> Result<event_bus::lane::LaneCloseResult, WorkbenchError> {
        read_lane(&self.runtime, &request.lane_id)?;
        self.runtime
            .close_lane_from_host(rt::LaneHumanContext, request)
            .map_err(|e| failure(e.code))
    }
    /// Caller holds the authoritative family lock through this call and any save.
    pub fn apply(
        &self,
        request: rt::LaneManagementRequest,
        guard: Option<rt::LaneAttachGuard>,
    ) -> Result<rt::LaneManagementOutcome, WorkbenchError> {
        if matches!(
            request.action,
            rt::LaneManagementAction::Move { .. } | rt::LaneManagementAction::Reattach { .. }
        ) {
            // The two that give a lane a lead tell an unreadable lane row from a database
            // that is momentarily unavailable; every other action reads it as before.
            read_lane_classified(&self.runtime, |db| db.lane(&request.lane_id))?;
        } else {
            read_lane(&self.runtime, &request.lane_id)?;
        }
        self.runtime
            .manage_lane_from_host(rt::LaneHumanContext, request, guard)
            .map_err(|e| failure(e.code))
    }
}
/// The count a person is shown: absent when nothing was withdrawn.
fn withdrawn_count(count: Option<u64>) -> Option<u32> {
    count
        .filter(|count| *count > 0)
        .map(|count| u32::try_from(count).unwrap_or(u32::MAX))
}

fn failure(code: &str) -> WorkbenchError {
    let kind = match code {
        "stale_management_revision"
        | "stale_family_revision"
        | "stale_management"
        | "stale_request"
        | "stale_ready"
        | "stale_brief" => ErrorCode::StaleRevision,
        "not_current_lead" | "human_action_required" => ErrorCode::PermissionDenied,
        "storage_unavailable" => ErrorCode::StorageUnavailable,
        "lane_unavailable" => ErrorCode::NotFound,
        "invalid_input" => ErrorCode::InvalidRequest,
        _ => ErrorCode::Conflict,
    };
    WorkbenchError::new(
        kind,
        code,
        if kind == ErrorCode::StaleRevision {
            RetryAdvice::AfterResync
        } else {
            RetryAdvice::Never
        },
    )
}
fn read_lane(runtime: &AgentRuntime, id: &str) -> Result<LaneRecord, WorkbenchError> {
    runtime
        .with_storage_reader(|db| db.lane(id))
        .map_err(|_| failure("storage_unavailable"))?
        .flatten()
        .ok_or_else(|| failure("lane_unavailable"))
}
/// Like [`read_lane`] for what a person reads before moving a lane: a lane row that cannot be
/// decoded is told apart from a database that is momentarily unavailable, because only the
/// first has no next step but to tell the operator.
fn read_lane_classified(
    runtime: &AgentRuntime,
    read: impl FnOnce(&storage::Database) -> Result<Option<LaneRecord>, storage::StorageError>,
) -> Result<LaneRecord, WorkbenchError> {
    runtime
        .with_storage_reader(read)
        .map_err(|e| {
            failure(if e.is_data_decode_error() {
                "lane_records_unreadable"
            } else {
                "storage_unavailable"
            })
        })?
        .flatten()
        .ok_or_else(|| failure("lane_unavailable"))
}
fn policy(policy: event_bus::LanePolicy) -> wire::LaneManagementPolicy {
    match policy {
        event_bus::LanePolicy::Attached => wire::LaneManagementPolicy::Attached,
        event_bus::LanePolicy::Summary => wire::LaneManagementPolicy::Summary,
        event_bus::LanePolicy::Detached => wire::LaneManagementPolicy::Detached,
    }
}
fn request(value: wire::LaneManagementRequest) -> rt::LaneManagementRequest {
    rt::LaneManagementRequest {
        operation_id: value.operation_id.as_str().to_owned(),
        lane_id: value.lane_id.as_str().to_owned(),
        expected_management_revision: value.expected_management_revision.0,
        action: match value.action {
            wire::LaneManagementAction::SetPolicy { policy } => {
                rt::LaneManagementAction::SetPolicy {
                    policy: match policy {
                        wire::ManagedLanePolicy::Attached => rt::ManagedLanePolicy::Attached,
                        wire::ManagedLanePolicy::Summary => rt::ManagedLanePolicy::Summary,
                    },
                }
            }
            wire::LaneManagementAction::Detach => rt::LaneManagementAction::Detach,
            wire::LaneManagementAction::Reattach {
                lead_thread_id,
                expected_lead_root_run_id,
            } => rt::LaneManagementAction::Reattach {
                lead_thread_id: lead_thread_id.as_str().into(),
                expected_lead_root_run_id: expected_lead_root_run_id.as_str().into(),
            },
            wire::LaneManagementAction::Move {
                lead_thread_id,
                expected_lead_root_run_id,
                confirmed_live_lead,
            } => rt::LaneManagementAction::Move {
                lead_thread_id: lead_thread_id.as_str().into(),
                expected_lead_root_run_id: expected_lead_root_run_id.as_str().into(),
                confirmed_live_lead: confirmed_live_lead.map(|t| t.as_str().to_owned()),
            },
        },
    }
}

// The core reads only the independent family's state, never GUI drafts or
// derived tree caches. Missing/malformed files fail closed. It never saves or
// ACKs sidebar projection: a desktop repairs that durable pending revision.
#[derive(serde::Deserialize)]
struct SidebarFamilies {
    version: u32,
    families: Vec<Family>,
    #[serde(default)]
    threads: Vec<ThreadArchiveRevision>,
}
#[derive(serde::Deserialize)]
struct ThreadArchiveRevision {
    id: String,
    #[serde(default)]
    effective_archive: Option<serde::de::IgnoredAny>,
}
#[derive(serde::Deserialize)]
struct Family {
    key: String,
    #[serde(default)]
    membership_epoch: u64,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    archive_revision: u64,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    pin_revision: u64,
}
struct FamilyLock(std::fs::File);
impl FamilyLock {
    fn acquire(path: &Path) -> Result<Self, WorkbenchError> {
        let mut name = path
            .file_name()
            .ok_or_else(|| failure("storage_unavailable"))?
            .to_os_string();
        name.push(".lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_file_name(name))
            .map_err(|_| failure("storage_unavailable"))?;
        file.try_lock().map_err(|_| {
            WorkbenchError::new(
                ErrorCode::Busy,
                "sidebar is locked",
                RetryAdvice::SameRequest,
            )
        })?;
        Ok(Self(file))
    }
}
impl Drop for FamilyLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
fn family(
    runtime: &AgentRuntime,
    path: &Path,
    lane: &LaneRecord,
) -> Result<(wire::LaneFamilyRevision, rt::LaneAttachGuard), WorkbenchError> {
    let epoch = lane
        .detached_since_management_revision
        .ok_or_else(|| failure("invalid_policy_transition"))?;
    let sidebar: SidebarFamilies =
        serde_json::from_slice(&std::fs::read(path).map_err(|_| failure("storage_unavailable"))?)
            .map_err(|_| failure("projection_pending"))?;
    if sidebar.version != 2 {
        return Err(failure("projection_pending"));
    }
    let row = runtime
        .with_storage_reader(|db| db.thread(&lane.thread_id))
        .map_err(|_| failure("storage_unavailable"))?
        .flatten()
        .ok_or_else(|| failure("lane_unavailable"))?;
    let mut revision = wire::LaneFamilyRevision {
        key: ThreadId::new(&lane.thread_id)?,
        membership_epoch: Revision(epoch),
        archive_revision: Revision(
            if sidebar
                .threads
                .iter()
                .any(|t| t.id == lane.thread_id && t.effective_archive.is_some())
            {
                0
            } else {
                row.archive_revision.unwrap_or(0)
            },
        ),
        pin_revision: Revision(row.pin_revision.unwrap_or(0)),
    };
    let mut guard = rt::LaneAttachGuard {
        pinned: row.pinned,
        archived: row.archived,
    };
    let mut matching = sidebar
        .families
        .iter()
        .filter(|f| f.key == lane.thread_id && f.membership_epoch == epoch);
    if let Some(f) = matching.next() {
        if matching.next().is_some() {
            return Err(failure("projection_pending"));
        }
        revision.archive_revision.0 = revision.archive_revision.0.max(f.archive_revision);
        revision.pin_revision.0 = revision.pin_revision.0.max(f.pin_revision);
        // Conservative when a file edit has not yet reached its SQL mirror.
        guard.pinned |= f.pinned;
        guard.archived |= f.archived;
    }
    Ok((revision, guard))
}
impl CommandHost {
    /// Human close or discard of a lane's ledger entry. Reached by the wire
    /// `lanes/close_lane` command and by in-process human callers. No agent tool, MCP method
    /// or agent dispatch reaches it: an agent provenance is refused, so a claimed human actor
    /// in a message cannot close.
    pub fn close_lane_human(
        &mut self,
        request: runtime::lane_close::HumanLaneCloseRequest,
        provenance: &Provenance,
    ) -> Result<event_bus::lane::LaneCloseResult, WorkbenchError> {
        let adapter = HumanLaneManagement::new(self.service().runtime().clone());
        let result = adapter.close_lane_as(request, provenance)?;
        if let Err(error) = self.projection().refresh_models() {
            tracing::warn!(?error.code, "lane projection refresh failed");
        }
        Ok(result)
    }
    pub(crate) fn close_lane_command(
        &mut self,
        input: wire::CloseLane,
        provenance: &Provenance,
    ) -> Result<CommandReply, WorkbenchError> {
        let request = runtime::lane_close::HumanLaneCloseRequest {
            lane_id: input.lane_id.as_str().to_owned(),
            ready_seq: input.ready_seq.map(|seq| seq.0),
            expected_management_revision: input.expected_management_revision.0,
            expected_request_revision: input.expected_request_revision.0,
            discard: input.kind == wire::HumanLaneCloseKind::Discard,
            note: input.note,
            surface: String::new(),
            client_id: None,
        };
        let closed = self.close_lane_human(request, provenance)?;
        let already_closed = closed.outcome == event_bus::lane::LaneCloseOutcome::AlreadyClosed;
        let result = wire::LaneCloseResult {
            lane_id: workbench_protocol::lane_attention::LaneId::new(closed.lane_id)?,
            close_id: closed.close_id,
            kind: match closed.kind {
                event_bus::lane::LaneCloseKind::LeadClosed => wire::LaneCloseRecordKind::LeadClosed,
                event_bus::lane::LaneCloseKind::HumanClosed => {
                    wire::LaneCloseRecordKind::HumanClosed
                }
                event_bus::lane::LaneCloseKind::Discarded => wire::LaneCloseRecordKind::Discarded,
            },
            ready_seq: closed.ready_seq.map(workbench_protocol::wire::Sequence),
            management_revision: Revision(closed.management_revision),
            request_revision: Revision(closed.closed_revision),
            already_closed,
        };
        Ok(CommandReply {
            disposition: if already_closed {
                CommandDisposition::AlreadyApplied
            } else {
                CommandDisposition::Accepted
            },
            ..CommandReply::with_result(CommandResult::Lanes(LanesResult::Closed(result)))
        })
    }
    /// Uses the shared sidebar at `path` for lanes, then removes at once the
    /// attachments of tombstoned threads and of family archives whose temporary
    /// file `grace` already ended (the same grace the rest of the core uses).
    pub fn with_lane_sidebar_path(
        mut self,
        path: PathBuf,
        grace: crate::archive_grace::ArchiveGrace,
    ) -> Self {
        self.lane_sidebar_path = Some(path);
        self.archive_grace = grace;
        if let Err(error) = self.reconcile_attachments() {
            tracing::warn!(code = ?error.code, "attachment startup cleanup incomplete; retry on next startup");
        }
        self
    }
    pub(crate) fn manage_lane_command(
        &mut self,
        input: wire::ManageLane,
        provenance: &Provenance,
    ) -> Result<CommandReply, WorkbenchError> {
        if provenance.actor != Actor::Human {
            return Err(failure("human_action_required"));
        }
        let adapter = HumanLaneManagement::new(self.service().runtime().clone());
        let request = request(input.request);
        // Giving a lane a lead is a person at a desktop or web surface: not a CLI, not an agent.
        if matches!(
            request.action,
            rt::LaneManagementAction::Reattach { .. } | rt::LaneManagementAction::Move { .. }
        ) && !matches!(
            provenance.surface,
            workbench_protocol::envelope::Surface::Desktop
                | workbench_protocol::envelope::Surface::Web
        ) {
            return Err(failure("human_action_required"));
        }
        let outcome = if matches!(request.action, rt::LaneManagementAction::Reattach { .. }) {
            // A replay is answered before validating a now-obsolete drag state.
            // A new transition cannot commit without its authoritative family guard.
            match adapter.apply(request.clone(), None) {
                Ok(replayed) => replayed,
                Err(error) if error.message == "stale_family_revision" => {
                    let path = self
                        .lane_sidebar_path
                        .as_ref()
                        .ok_or_else(|| failure("storage_unavailable"))?;
                    let _lock = FamilyLock::acquire(path)?;
                    let lane = read_lane_classified(self.service().runtime(), |db| {
                        db.lane(&request.lane_id)
                    })?;
                    let (revision, guard) = family(self.service().runtime(), path, &lane)?;
                    if input.expected_family_revision.as_ref() != Some(&revision) {
                        return Err(failure("stale_family_revision"));
                    }
                    adapter.apply(request, Some(guard))?
                }
                Err(error) => return Err(error),
            }
        } else {
            if input.expected_family_revision.is_some() {
                return Err(failure("invalid_input"));
            }
            adapter.apply(request, None)?
        };
        let op = outcome.operation;
        let lane = op.lane;
        let result = wire::LaneManagementResult {
            operation_id: wire::LaneManagementOperationId::new(op.operation_id)?,
            lane_id: workbench_protocol::lane_attention::LaneId::new(lane.lane_id)?,
            thread_id: ThreadId::new(lane.thread_id)?,
            lead_thread_id: lane.lead_thread_id.map(ThreadId::new).transpose()?,
            policy: policy(lane.policy),
            management_revision: Revision(lane.management_revision),
            detached_since_management_revision: lane
                .detached_since_management_revision
                .map(Revision),
            family_topology_revision: Revision(op.family_topology_revision),
            changed: op.changed,
            replayed: op.replayed,
            projection_pending: op.projection_pending || outcome.refresh_pending,
            withdrawn_instructions: withdrawn_count(op.withdrawn_instructions),
        };
        if let Err(error) = self.projection().refresh_models() {
            tracing::warn!(?error.code, "lane projection refresh failed");
        }
        Ok(CommandReply {
            disposition: if result.replayed {
                CommandDisposition::AlreadyApplied
            } else {
                CommandDisposition::Accepted
            },
            ..CommandReply::with_result(CommandResult::Lanes(LanesResult::Managed(result)))
        })
    }
    pub(crate) fn lane_management_state(
        &self,
        id: &str,
    ) -> Result<wire::LaneManagementState, WorkbenchError> {
        let lane = read_lane_classified(self.service().runtime(), |db| db.lane(id))?;
        self.lane_management_state_of(lane)
    }
    /// The state of the lane that owns `thread_id`: what a drag in the sidebar knows.
    pub(crate) fn thread_lane_management_state(
        &self,
        thread_id: &str,
    ) -> Result<wire::LaneManagementState, WorkbenchError> {
        let lane =
            read_lane_classified(self.service().runtime(), |db| db.lane_by_thread(thread_id))?;
        self.lane_management_state_of(lane)
    }
    fn lane_management_state_of(
        &self,
        lane: LaneRecord,
    ) -> Result<wire::LaneManagementState, WorkbenchError> {
        let runtime = self.service().runtime();
        let lead_execution = match lane
            .lead_thread_id
            .as_deref()
            .filter(|_| lane.policy != event_bus::LanePolicy::Detached)
        {
            Some(lead) => Some(match runtime.lane_lead_execution(lead) {
                Ok(rt::LeadExecution::Live) => wire::LeadExecution::Live,
                Ok(rt::LeadExecution::Stopped) => wire::LeadExecution::Stopped,
                Ok(rt::LeadExecution::Remote) => wire::LeadExecution::Remote,
                Err(error) => return Err(failure(error.code)),
            }),
            None => None,
        };
        let family_revision = if lane.detached_since_management_revision.is_some() {
            self.lane_sidebar_path.as_ref().and_then(|path| {
                let _lock = FamilyLock::acquire(path).ok()?;
                family(runtime, path, &lane).ok().map(|(rev, _)| rev)
            })
        } else {
            None
        };
        Ok(wire::LaneManagementState {
            lane_id: workbench_protocol::lane_attention::LaneId::new(lane.lane_id)?,
            thread_id: ThreadId::new(lane.thread_id)?,
            lead_thread_id: lane.lead_thread_id.map(ThreadId::new).transpose()?,
            policy: policy(lane.policy),
            management_revision: Revision(lane.management_revision),
            detached_since_management_revision: lane
                .detached_since_management_revision
                .map(Revision),
            family_revision,
            lead_execution,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::withdrawn_count;

    // Given: the withdrawal count of a management operation as storage returns it
    // When: it is turned into the result a person reads
    // Then: none and zero are left out, and a count too large for the wire saturates
    #[test]
    fn a_management_result_reports_only_a_positive_saturating_count() {
        assert_eq!(withdrawn_count(None), None);
        assert_eq!(withdrawn_count(Some(0)), None);
        assert_eq!(withdrawn_count(Some(2)), Some(2));
        assert_eq!(withdrawn_count(Some(u64::MAX)), Some(u32::MAX));
    }
}
