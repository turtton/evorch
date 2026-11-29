//! Validate the saved boundary independently of the sidebar reservation.
use super::*;
use crate::areas::workspace::WorkspaceArea;
use crate::commands::{ComposerRole as HostRole, ReservedFork};
use workbench_protocol::commands::{ComposerRole, ForkSeed, SendChat};
use workbench_protocol::ids::ProjectId;
use workbench_protocol::views::BranchOrigin;
use workspace_state::ThreadChatRole;

fn unavailable() -> WorkbenchError {
    WorkbenchError::new(
        ErrorCode::StorageUnavailable,
        "cannot read fork source storage",
        RetryAdvice::SameRequest,
    )
}

impl CommandHost {
    pub(super) fn branch_thread(
        &self,
        project: &ProjectId,
        thread: &ThreadId,
        seed: &ForkSeed,
    ) -> Result<CommandReply, WorkbenchError> {
        let (parent_thread, role) = Self::validate_fork_source(
            self.service.runtime(),
            self.project_root(project)?,
            project,
            seed,
            None,
        )?;
        if &parent_thread == thread {
            return Err(error(
                ErrorCode::Conflict,
                "the source thread cannot be the branch destination",
            ));
        }
        let disposition = self.areas.workspace.reserve_branch(
            project,
            thread,
            &BranchOrigin {
                parent_thread,
                point: seed.clone(),
            },
            role,
        )?;
        // The sidebar write is the commit point; existing projection repair also
        // runs after restart. Never turn a committed reservation into a failure.
        if let Err(error) = self.projection.refresh_models() {
            tracing::warn!(code = ?error.code, "branch projection deferred");
        }
        Ok(CommandReply {
            disposition,
            ..CommandReply::accepted()
        })
    }

    pub(in crate::ingress) fn validate_wire_fork(
        &self,
        send: &SendChat,
    ) -> Result<Option<ReservedFork>, WorkbenchError> {
        Self::validate_wire_fork_with(&self.areas.workspace, self.service.runtime(), send, || {
            self.project_root(&send.project)
        })
    }

    // The retained ingress supplies its prepared handles so it can do the
    // same validation without holding CommandHost during sidebar or DB reads.
    pub(in crate::ingress) fn validate_wire_fork_with(
        workspace: &WorkspaceArea,
        runtime: &runtime::AgentRuntime,
        send: &SendChat,
        project_root: impl FnOnce() -> Result<PathBuf, WorkbenchError>,
    ) -> Result<Option<ReservedFork>, WorkbenchError> {
        let recorded = workspace.recorded_fork(&send.thread)?;
        // The sidebar commits the reservation even if its SQLite row is still missing.
        if recorded.as_ref().is_some_and(|fork| {
            fork.project_id != workspace_state::ProjectId::new(send.project.as_str())
        }) {
            return Err(error(
                ErrorCode::PermissionDenied,
                "the reserved branch belongs to another project",
            ));
        }
        if let Some(seed) = &send.fork_seed {
            if recorded
                .as_ref()
                .is_some_and(|fork| fork.origin.point != *seed)
            {
                return Err(error(
                    ErrorCode::Conflict,
                    "fork seed differs from the reserved branch point",
                ));
            }
            let (parent, _) = Self::validate_fork_source(
                runtime,
                project_root()?,
                &send.project,
                seed,
                Some(send.composer_role),
            )?;
            if parent == send.thread {
                return Err(error(
                    ErrorCode::Conflict,
                    "the source thread cannot be the branch destination",
                ));
            }
            return Ok(None);
        }
        // Carry the fallback without applying it. The service tries delivery
        // and recovery before deciding whether to use it for a new root.
        Ok(recorded.map(|fork| reserved(fork.origin, fork.role)))
    }

    fn validate_fork_source(
        runtime: &runtime::AgentRuntime,
        root: PathBuf,
        project: &ProjectId,
        seed: &ForkSeed,
        expected_role: Option<ComposerRole>,
    ) -> Result<(ThreadId, ThreadChatRole), WorkbenchError> {
        let root = root
            .canonicalize()
            .map_err(|_| error(ErrorCode::NotFound, "project root is unavailable"))?;
        let run = seed.source_run_id.as_str();
        let resolved = runtime
            .with_storage_reader(|db| {
                let Some(link) = db.thread_of_run(run)? else {
                    return Ok(None);
                };
                let Some(thread) = db.thread(&link.thread_id)? else {
                    return Ok(None);
                };
                let lane = db.lane_by_thread(&thread.thread_id)?.is_some();
                Ok(Some((link, thread, lane, db.run_context_meta(run)?)))
            })
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        let (link, parent, lane, meta) = resolved.ok_or_else(|| {
            error(
                ErrorCode::NotFound,
                "fork source conversation was not found",
            )
        })?;
        if parent.superseded
            || parent.project_root.as_deref() != Some(root.to_string_lossy().as_ref())
            || parent
                .project_id
                .as_deref()
                .is_some_and(|id| id != project.as_str())
        {
            return Err(error(
                ErrorCode::NotFound,
                "fork source is not visible in this project",
            ));
        }
        if lane || parent.lineage_kind == Some(storage::threads::ThreadLineageKind::Lane) {
            return Err(error(
                ErrorCode::InvalidRequest,
                "cannot branch from a thread that belongs to a lane",
            ));
        }
        if link.depth != 0 || link.root_run_id != run {
            return Err(error(
                ErrorCode::InvalidRequest,
                "only root chat runs can be forked",
            ));
        }
        let count = seed.context_len.get();
        if count == 0
            || i64::try_from(count).is_err()
            || !runtime
                .with_storage_reader(|db| db.has_turn_boundary(run, count))
                .map_err(|_| unavailable())?
                .ok_or_else(unavailable)?
        {
            return Err(error(
                ErrorCode::InvalidRequest,
                "the run did not publish this turn boundary",
            ));
        }
        let meta = meta.ok_or_else(|| {
            error(
                ErrorCode::RestoreBlocked,
                "the source run has no saved context",
            )
        })?;
        let (role, runtime_role) = match meta.role.as_str() {
            "Worker" => (ThreadChatRole::Worker, runtime::Role::Worker),
            "Orchestrator" => (ThreadChatRole::Orchestrator, runtime::Role::Orchestrator),
            _ => {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "the source run is not a supported chat role",
                ));
            }
        };
        let named_chat = meta.name == format!("chat:{}:{}", meta.role, parent.thread_id);
        // Recovery may preserve the root binding but save its context under the bare role.
        let bound_chat = parent.root_run_id.as_deref() == Some(run)
            && parent.chat_role.as_deref() == Some(meta.role.as_str())
            && meta.name == meta.role;
        if meta.parent_run_id.is_some() || !(named_chat || bound_chat) {
            return Err(error(
                ErrorCode::InvalidRequest,
                "only root chat runs can be forked",
            ));
        }
        if expected_role.is_some_and(|requested| sidebar_role(requested) != role) {
            return Err(error(
                ErrorCode::InvalidRequest,
                "chat role differs from the source conversation",
            ));
        }
        runtime
            .validate_chat_fork_seed(
                &runtime::ChatForkSeed {
                    source_run_id: run.into(),
                    context_len: count,
                },
                runtime_role,
            )
            .map_err(|e| error(ErrorCode::RestoreBlocked, &e.to_string()))?;
        Ok((
            ThreadId::new(parent.thread_id).map_err(|_| unavailable())?,
            role,
        ))
    }
}

fn sidebar_role(role: ComposerRole) -> ThreadChatRole {
    match role {
        ComposerRole::Worker => ThreadChatRole::Worker,
        ComposerRole::Orchestrator => ThreadChatRole::Orchestrator,
    }
}

fn reserved(origin: BranchOrigin, role: Option<ThreadChatRole>) -> ReservedFork {
    ReservedFork {
        seed: runtime::ChatForkSeed {
            source_run_id: origin.point.source_run_id.to_string(),
            context_len: origin.point.context_len.get(),
        },
        role: role.map(|role| match role {
            ThreadChatRole::Worker => HostRole::Worker,
            ThreadChatRole::Orchestrator => HostRole::Orchestrator,
        }),
    }
}
