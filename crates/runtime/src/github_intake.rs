//! The reserved purpose of a GitHub intake run and the checks that keep it reserved. It
//! mirrors [`crate::discord_intake`]. The three tools such a run is offered are named here;
//! no build registers them yet, and nothing in this module can start a run.

use std::{path::Path, sync::Arc};

use config::{GithubGeneration, agent_categories::CategoryId};

use crate::{AgentRuntime, Role, RunConfig, RunId, RunPurpose, runtime::lock_runs};

pub const GITHUB_READ: &str = "github_read";
pub const GITHUB_COMMENT: &str = "github_comment";
pub const GITHUB_PROPOSE_WORK: &str = "github_propose_work";

/// The three tools of a GitHub intake run, in the order of their names: the catalog is fixed
/// when the run starts, and no state of the connection adds or removes one.
pub const GITHUB_INTAKE_TOOLS: [&str; 3] = [GITHUB_COMMENT, GITHUB_PROPOSE_WORK, GITHUB_READ];
/// The model category of an intake run. Its overlay is the run's guidance.
pub const INTAKE_CATEGORY: &str = CategoryId::Intake.as_str();
/// Saved intake runs resume only through renewed host authority, like a setup run.
pub(crate) const RENEWAL_REQUIRED: &str = "github_intake_authority_renewal_required";
pub(crate) const REFUSED: &str =
    "A GitHub intake conversation cannot be started, restored or derived this way.";

/// What the runtime asks the host before it accepts or serves an intake run.
#[derive(Debug, Clone, Copy)]
pub struct GithubClaim<'a> {
    pub project_root: &'a Path,
    pub thread: &'a str,
    pub generation: GithubGeneration,
}

/// Implemented by the host over the user's configuration. A run's own saved purpose is never
/// authority: it is compared with what this says now.
///
/// The final registration asks while its caller holds the spawn intent and the admission
/// lock. An implementation therefore takes neither the run table, the admissions nor the
/// spawn intents, and calls no [`AgentRuntime`] method that does. Of saved runs it reads only
/// the start records, [`AgentRuntime::saved_intake_marker_kind`] and
/// [`AgentRuntime::saved_github_intake_marker`].
pub trait GithubIntakeAuthority: Send + Sync {
    /// Whether the user's current, enabled GitHub intake of this project root is this one
    /// and runs on this thread.
    fn is_current(&self, claim: GithubClaim<'_>) -> bool;
}

impl RunPurpose {
    /// The intake a GitHub intake run was started for.
    pub fn github_intake(self) -> Option<GithubGeneration> {
        match self {
            Self::GithubIntake { generation } => Some(generation),
            _ => None,
        }
    }
}

/// The only shape of run that may carry the purpose: the shape of a Discord intake, with the
/// intake category.
pub(crate) fn valid_config(config: &RunConfig, role: Role, parent: Option<RunId>) -> bool {
    config.purpose.github_intake().is_some()
        && role == Role::Orchestrator
        && parent.is_none()
        && config.lane_scope.is_none()
        && config.conversation
        && config.interactive
        && config.keep_alive
        && config.project_root.is_some()
        && config.category.as_deref() == Some(INTAKE_CATEGORY)
        && config.load_skills.is_empty()
        && config.allowed_skill_roots.is_empty()
        && config.skill_mentions.is_empty()
        && config.initial_thread_goal.is_none()
        && config.review_basis.is_none()
        && config.memory.is_none()
        && config.task_id.is_none()
        && !config.learning_internal
}

/// The start record of a new intake root, after its shape check. Only test builds can write
/// one: a product build enables no GitHub intake, so it refuses before anything is written.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn start_record(
    config: &RunConfig,
    role: Role,
    generation: GithubGeneration,
) -> Result<String, crate::RuntimeError> {
    if valid_config(config, role, None) {
        Ok(format!("github:{generation}"))
    } else {
        Err(refused())
    }
}

/// The product build's side of [`start_record`]: it refuses every GitHub intake.
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) fn start_record(
    _: &RunConfig,
    _: Role,
    _: GithubGeneration,
) -> Result<String, crate::RuntimeError> {
    Err(refused())
}

/// Whether `error` is the GitHub intake check refusing a registration of an intake run.
pub(crate) fn refused_by_check(intake: bool, error: &crate::RuntimeError) -> bool {
    intake && matches!(error, crate::RuntimeError::Model { reason } if reason == REFUSED)
}

fn refused() -> crate::RuntimeError {
    crate::RuntimeError::Model {
        reason: REFUSED.into(),
    }
}

impl AgentRuntime {
    /// Declared by host composition once. Without it no intake run is accepted.
    pub fn declare_github_intake(&self, authority: Arc<dyn GithubIntakeAuthority>) {
        let _ = self.shared.github_intake.set(authority);
    }

    /// The intake check of whichever service `config` claims, for the admission of `run`.
    /// Every other purpose passes.
    pub(crate) fn validate_intake_for(
        &self,
        run: RunId,
        parent: Option<RunId>,
        role: Role,
        config: &RunConfig,
        thread: Option<&str>,
    ) -> Result<(), crate::RuntimeError> {
        self.validate_discord_intake_for(run, parent, role, config, thread)?;
        self.validate_github_intake(parent, role, config, thread)
    }

    /// Whether `config` may be registered or restored with this purpose. Every other purpose
    /// passes; a GitHub intake purpose needs the declared authority and a valid shape.
    pub(crate) fn validate_github_intake(
        &self,
        parent: Option<RunId>,
        role: Role,
        config: &RunConfig,
        thread: Option<&str>,
    ) -> Result<(), crate::RuntimeError> {
        let Some(generation) = config.purpose.github_intake() else {
            return Ok(());
        };
        let current = valid_config(config, role, parent)
            && config
                .project_root
                .as_deref()
                .zip(thread)
                .is_some_and(|(root, thread)| {
                    self.shared.github_intake.get().is_some_and(|authority| {
                        authority.is_current(GithubClaim {
                            project_root: root,
                            thread,
                            generation,
                        })
                    })
                });
        if current { Ok(()) } else { Err(refused()) }
    }

    /// The intake `run` serves, if `run` is a live intake root conversing on `thread` and
    /// the host still holds that intake. A tool executes only on `Some`.
    pub fn github_intake_caller(&self, run: RunId, thread: &str) -> Option<GithubGeneration> {
        let authority = self.shared.github_intake.get()?;
        let (generation, root) = {
            let runs = lock_runs(&self.shared.runs);
            let entry = runs.get(&run)?;
            if !valid_config(&entry.config, entry.role, entry.parent) {
                return None;
            }
            (
                entry.config.purpose.github_intake()?,
                entry.config.project_root.clone()?,
            )
        };
        (self.goal_thread(run).as_deref() == Some(thread)
            && authority.is_current(GithubClaim {
                project_root: &root,
                thread,
                generation,
            }))
        .then_some(generation)
    }

    /// A saved intake marker identifies which authority must be renewed; it is not
    /// authority. Err when it and the presented configuration disagree, or when the thread
    /// being restored into is not the saved one and the current intake's.
    pub(crate) fn verify_github_intake_restore(
        &self,
        descriptor: Option<&crate::restore::RunRestoreDescriptor>,
        config: &RunConfig,
        role: Role,
        parent: Option<RunId>,
        thread: Option<&str>,
    ) -> Result<bool, crate::RuntimeError> {
        let saved = descriptor.and_then(|d| d.github_intake);
        if saved != config.purpose.github_intake() {
            return Err(refused());
        }
        self.validate_github_intake(parent, role, config, thread)?;
        let Some(descriptor) = descriptor.filter(|_| saved.is_some()) else {
            return Ok(false);
        };
        if descriptor.non_restorable_reason.as_deref() != Some(RENEWAL_REQUIRED)
            || descriptor.restorable
            || descriptor.parent_run_id.is_some()
            || descriptor.role != Role::Orchestrator.name()
            || descriptor.thread_id.as_deref() != thread
            || config.project_root != descriptor.project_root
            || descriptor
                .mcp_snapshot
                .as_ref()
                .is_some_and(|snapshot| !snapshot.tools.is_empty())
            || !same_tools(&descriptor.tool_names)
        {
            return Err(refused());
        }
        Ok(true)
    }
}

/// Whether a saved catalog is exactly the three tools of the intake, in any order.
fn same_tools(saved: &[String]) -> bool {
    let mut saved: Vec<&str> = saved.iter().map(String::as_str).collect();
    saved.sort_unstable();
    saved == GITHUB_INTAKE_TOOLS
}

#[cfg(test)]
pub(crate) mod tests;
