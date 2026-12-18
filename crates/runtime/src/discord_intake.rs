//! The reserved purpose of a Discord intake run and the checks that keep it reserved
//! (ADR 0047 §1, D-08, ADR 0049 §5). The six tools it is offered are named here. Nothing in this
//! module can start a run.

use std::{path::Path, sync::Arc};

use config::{ConnectionGeneration, DiscordId, IntakeGeneration, PolicyVersion};

use crate::{AgentRuntime, Role, RunConfig, RunId, RunPurpose, runtime::lock_runs};

pub const DISCORD_READ: &str = "discord_read";
pub const DISCORD_REPLY: &str = "discord_reply";
pub const DISCORD_SUBSCRIBE: &str = "discord_subscribe";
pub const DISCORD_DELETE_MESSAGE: &str = "discord_delete_message";
pub const DISCORD_SET_MEMBER_ROLE: &str = "discord_set_member_role";
pub const INTAKE_PROPOSE_WORK: &str = "intake_propose_work";

/// The six tools of an intake run, in the order of their names: the catalog is fixed when the run
/// starts (ADR 0049 §5), and no state of the connection adds or removes one.
pub const INTAKE_TOOLS: [&str; 6] = [
    DISCORD_DELETE_MESSAGE,
    DISCORD_READ,
    DISCORD_REPLY,
    DISCORD_SET_MEMBER_ROLE,
    DISCORD_SUBSCRIBE,
    INTAKE_PROPOSE_WORK,
];
/// Saved intake runs resume only through renewed host authority, like a setup run.
pub(crate) const RENEWAL_REQUIRED: &str = "discord_intake_authority_renewal_required";
pub(crate) const REFUSED: &str =
    "A Discord intake conversation cannot be started, restored or derived this way.";

/// Whether `error` is the intake check refusing a registration of an intake run.
pub(crate) fn refused_by_check(intake: bool, error: &crate::RuntimeError) -> bool {
    intake && matches!(error, crate::RuntimeError::Model { reason } if reason == REFUSED)
}

/// What the runtime asks the host before it accepts or serves an intake run. The generation is
/// the intake's (its project, thread, bot and credential), not any one source's: a source that
/// comes or goes leaves a running intake conversation current.
#[derive(Debug, Clone, Copy)]
pub struct IntakeClaim<'a> {
    pub project_root: &'a Path,
    pub thread: &'a str,
    pub generation: IntakeGeneration,
}

/// One source of an intake as the host judges it now: the connection and the policy version
/// its notices must have been detected under to be adopted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeSource {
    pub channel: DiscordId,
    pub generation: ConnectionGeneration,
    pub policy: PolicyVersion,
}

/// Implemented by the host over the user's configuration. A run's own saved purpose is
/// never authority: it is compared with what this says now.
pub trait DiscordIntakeAuthority: Send + Sync {
    /// Whether the user's current, enabled binding for this project root names this intake
    /// (its thread, bot and credential), and the thread holds no work history.
    fn is_current(&self, claim: IntakeClaim<'_>) -> bool;

    /// The sources the host names for this intake right now, each under the connection and
    /// policy version it issues, under the same conditions as [`Self::is_current`]. Empty fails
    /// closed: nothing judged under an older connection or policy is delivered, so a hidden
    /// author never reaches the conversation.
    fn current_sources(&self, _claim: IntakeClaim<'_>) -> Vec<IntakeSource> {
        Vec::new()
    }
}

impl RunPurpose {
    /// The intake an intake run was started for.
    pub fn discord_intake(self) -> Option<IntakeGeneration> {
        match self {
            Self::DiscordIntake { generation } => Some(generation),
            _ => None,
        }
    }
}

/// The only shape of run that may carry the purpose: an interactive, long-lived
/// Orchestrator root with nothing attached beyond a project.
pub(crate) fn valid_config(config: &RunConfig, role: Role, parent: Option<RunId>) -> bool {
    config.purpose.discord_intake().is_some()
        && role == Role::Orchestrator
        && parent.is_none()
        && config.lane_scope.is_none()
        && config.conversation
        && config.interactive
        && config.keep_alive
        && config.project_root.is_some()
        && config.category.is_none()
        && config.load_skills.is_empty()
        && config.allowed_skill_roots.is_empty()
        && config.skill_mentions.is_empty()
        && config.initial_thread_goal.is_none()
        && config.review_basis.is_none()
        && config.memory.is_none()
        && config.task_id.is_none()
        && !config.learning_internal
}

impl AgentRuntime {
    /// Declared by host composition once. Without it no intake run is accepted.
    pub fn declare_discord_intake(&self, authority: Arc<dyn DiscordIntakeAuthority>) {
        let _ = self.shared.discord_intake.set(authority);
    }

    /// Whether `run` began as an intake root, its start was refused and settled as a failure, and
    /// it was never registered: the thread's intake start can be made again. Holds no runtime
    /// lock across its reads.
    #[must_use]
    pub fn failed_intake_start(&self, run: RunId) -> bool {
        let started = self
            .with_storage_reader(|db| db.thread_root_start(&run.to_string()))
            .ok()
            .flatten()
            .flatten()
            .is_some_and(|start| start.is_intake());
        if !started {
            return false;
        }
        let registered = lock_runs(&self.shared.runs).contains_key(&run);
        !registered && self.admission_failure(run).is_some()
    }

    /// [`Self::validate_discord_intake`] for the admission of `run`: while the authority is
    /// asked, `run` counts as an intake run of its thread, which already names it as its
    /// root. Only a run of the intake shape is let in, so nothing else is vouched for.
    pub(crate) fn validate_discord_intake_for(
        &self,
        run: RunId,
        parent: Option<RunId>,
        role: Role,
        config: &RunConfig,
        thread: Option<&str>,
    ) -> Result<(), crate::RuntimeError> {
        let admitting =
            config.purpose.discord_intake().is_some() && valid_config(config, role, parent);
        if admitting {
            self.shared
                .discord_intake_admitting
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(run);
        }
        let verdict = self.validate_discord_intake(parent, role, config, thread);
        if admitting {
            self.shared
                .discord_intake_admitting
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|pending| *pending != run);
        }
        verdict
    }

    /// Whether `config` may be registered or restored with this purpose. Every other
    /// purpose passes; an intake purpose needs the declared authority and a valid shape.
    pub(crate) fn validate_discord_intake(
        &self,
        parent: Option<RunId>,
        role: Role,
        config: &RunConfig,
        thread: Option<&str>,
    ) -> Result<(), crate::RuntimeError> {
        let Some(generation) = config.purpose.discord_intake() else {
            return Ok(());
        };
        // The destination thread is part of the claim: without one, or with another
        // project's or a working thread, nothing is accepted.
        let current = valid_config(config, role, parent)
            && config
                .project_root
                .as_deref()
                .zip(thread)
                .is_some_and(|(root, thread)| {
                    self.shared.discord_intake.get().is_some_and(|authority| {
                        authority.is_current(IntakeClaim {
                            project_root: root,
                            thread,
                            generation,
                        })
                    })
                });
        if current {
            Ok(())
        } else {
            Err(crate::RuntimeError::Model {
                reason: REFUSED.into(),
            })
        }
    }

    /// The intake `run` serves, if `run` is a live intake root conversing on
    /// `thread` and the host still holds that intake. A tool executes only on `Some`.
    pub fn discord_intake_caller(&self, run: RunId, thread: &str) -> Option<IntakeGeneration> {
        let authority = self.shared.discord_intake.get()?;
        let (generation, root) = {
            let runs = lock_runs(&self.shared.runs);
            let entry = runs.get(&run)?;
            if !valid_config(&entry.config, entry.role, entry.parent) {
                return None;
            }
            (
                entry.config.purpose.discord_intake()?,
                entry.config.project_root.clone()?,
            )
        };
        (self.goal_thread(run).as_deref() == Some(thread)
            && authority.is_current(IntakeClaim {
                project_root: &root,
                thread,
                generation,
            }))
        .then_some(generation)
    }

    /// [`Self::discord_intake_caller`] together with the sources the host names for that
    /// intake right now, each under the connection and policy it issues.
    pub(crate) fn discord_intake_sources(
        &self,
        run: RunId,
        thread: &str,
    ) -> Option<(IntakeGeneration, Vec<IntakeSource>)> {
        let generation = self.discord_intake_caller(run, thread)?;
        let authority = self.shared.discord_intake.get()?;
        let root = lock_runs(&self.shared.runs)
            .get(&run)?
            .config
            .project_root
            .clone()?;
        let sources = authority.current_sources(IntakeClaim {
            project_root: &root,
            thread,
            generation,
        });
        Some((generation, sources))
    }

    /// A saved intake marker identifies which authority must be renewed; it is not
    /// authority. Err when it and the presented configuration disagree, or when the thread
    /// being restored into is not the saved one and the current binding's intake.
    pub(crate) fn verify_discord_intake_restore(
        &self,
        descriptor: Option<&crate::restore::RunRestoreDescriptor>,
        config: &RunConfig,
        role: Role,
        parent: Option<RunId>,
        thread: Option<&str>,
    ) -> Result<bool, crate::RuntimeError> {
        let saved = descriptor.and_then(|d| d.discord_intake);
        if saved != config.purpose.discord_intake() {
            return Err(crate::RuntimeError::Model {
                reason: REFUSED.into(),
            });
        }
        self.validate_discord_intake(parent, role, config, thread)?;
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
            return Err(crate::RuntimeError::Model {
                reason: REFUSED.into(),
            });
        }
        Ok(true)
    }
}

/// Whether a saved catalog is exactly the six tools of the intake. The saved order is the registry's,
/// not the order of [`INTAKE_TOOLS`], and the order is no part of what makes a run an intake.
fn same_tools(saved: &[String]) -> bool {
    let mut saved: Vec<&str> = saved.iter().map(String::as_str).collect();
    saved.sort_unstable();
    let mut wanted = INTAKE_TOOLS.to_vec();
    wanted.sort_unstable();
    saved == wanted
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use serde_json::json;

    use super::*;
    use crate::ExecutionPolicy;

    pub(crate) const THREAD: &str = "thread-intake";

    /// Current only while `0` is set and only for the one intake thread.
    pub(crate) struct Authority(pub(crate) AtomicBool);

    impl DiscordIntakeAuthority for Authority {
        fn is_current(&self, claim: IntakeClaim<'_>) -> bool {
            self.0.load(Ordering::SeqCst) && claim.thread == THREAD
        }
    }

    fn generation(seed: u8) -> IntakeGeneration {
        IntakeGeneration::new(7, u64::from(seed))
    }

    pub(crate) fn intake_config() -> RunConfig {
        RunConfig {
            project_root: Some("/work/project".into()),
            purpose: RunPurpose::DiscordIntake {
                generation: generation(1),
            },
            interactive: true,
            keep_alive: true,
            conversation: true,
            ..Default::default()
        }
    }

    fn runtime() -> AgentRuntime {
        let bus = Arc::new(event_bus::EventBus::new(32));
        let model = Arc::new(crate::compose::UnconfiguredModel);
        AgentRuntime::new(bus.clone(), Arc::new(tools::ToolExecutor::new(bus)), model)
    }

    fn tools_of(role: Role, config: &RunConfig, is_root: bool) -> Vec<String> {
        let mut tools: Vec<String> = ExecutionPolicy::for_role(role)
            .for_run_config(config, is_root)
            .capabilities
            .allowed_tools
            .into_iter()
            .collect();
        tools.sort();
        tools
    }

    #[test]
    fn the_order_of_the_saved_tools_is_no_part_of_the_check() {
        let mut names: Vec<String> = INTAKE_TOOLS.iter().map(|tool| (*tool).to_owned()).collect();
        assert!(same_tools(&names));
        names.reverse();
        assert!(same_tools(&names));
        names.pop();
        assert!(!same_tools(&names));
        names.push("shell".into());
        assert!(!same_tools(&names));
    }

    #[test]
    fn the_intake_catalog_is_exactly_the_six_tools_and_only_for_a_valid_root() {
        assert_eq!(
            tools_of(Role::Orchestrator, &intake_config(), true),
            INTAKE_TOOLS
        );
        let invalid: Vec<(Role, RunConfig, bool)> = vec![
            (Role::Orchestrator, intake_config(), false),
            (Role::Worker, intake_config(), true),
            (Role::Explorer, intake_config(), true),
            (
                Role::Orchestrator,
                RunConfig {
                    conversation: false,
                    ..intake_config()
                },
                true,
            ),
            (
                Role::Orchestrator,
                RunConfig {
                    interactive: false,
                    ..intake_config()
                },
                true,
            ),
            (
                Role::Orchestrator,
                RunConfig {
                    project_root: None,
                    ..intake_config()
                },
                true,
            ),
            (
                Role::Orchestrator,
                RunConfig {
                    load_skills: vec!["skill".into()],
                    ..intake_config()
                },
                true,
            ),
            (
                Role::Orchestrator,
                RunConfig {
                    lane_scope: Some(event_bus::lane::LaneScope::Lane),
                    ..intake_config()
                },
                true,
            ),
        ];
        for (role, config, root) in invalid {
            assert!(
                tools_of(role, &config, root).is_empty(),
                "{role:?} root={root}"
            );
        }
    }

    #[test]
    fn ordinary_runs_never_gain_the_intake_tools() {
        for role in [
            Role::Orchestrator,
            Role::Worker,
            Role::Explorer,
            Role::Reviewer,
        ] {
            for config in [
                RunConfig::default(),
                RunConfig {
                    conversation: true,
                    ..Default::default()
                },
            ] {
                for root in [true, false] {
                    let tools = tools_of(role, &config, root);
                    assert!(!tools.iter().any(|t| INTAKE_TOOLS.contains(&t.as_str())));
                }
            }
        }
    }

    #[test]
    fn a_run_is_accepted_only_through_the_declared_current_authority() {
        let runtime = runtime();
        let config = intake_config();
        let refused = |runtime: &AgentRuntime, config: &RunConfig, role, parent| {
            runtime
                .validate_discord_intake(parent, role, config, Some(THREAD))
                .is_err()
        };
        assert!(refused(&runtime, &config, Role::Orchestrator, None));
        let authority = Arc::new(Authority(AtomicBool::new(false)));
        runtime.declare_discord_intake(authority.clone());
        assert!(refused(&runtime, &config, Role::Orchestrator, None));
        authority.0.store(true, Ordering::SeqCst);
        assert!(!refused(&runtime, &config, Role::Orchestrator, None));
        assert!(refused(&runtime, &config, Role::Worker, None));
        assert!(refused(
            &runtime,
            &config,
            Role::Orchestrator,
            Some(RunId::new(1))
        ));
        // The destination thread is part of the claim: unspecified or another thread fails.
        for thread in [None, Some("thread-other"), Some("")] {
            assert!(
                runtime
                    .validate_discord_intake(None, Role::Orchestrator, &config, thread)
                    .is_err(),
                "{thread:?}"
            );
        }
        // Ordinary purposes are untouched by the declaration.
        assert!(!refused(
            &runtime,
            &RunConfig::default(),
            Role::Worker,
            None
        ));
        assert!(
            runtime
                .discord_intake_caller(RunId::new(9), "thread")
                .is_none()
        );
    }

    #[tokio::test]
    async fn registration_of_an_unauthorised_intake_root_is_refused() {
        let runtime = runtime();
        runtime.declare_discord_intake(Arc::new(Authority(AtomicBool::new(false))));
        let run = runtime.delegate_background(Role::Orchestrator, "intake".into(), intake_config());
        let error = runtime.wait(run).await.unwrap_err();
        assert!(error.to_string().contains(REFUSED), "{error}");
        assert!(runtime.list_agents().is_empty());
    }

    #[tokio::test]
    async fn an_authorised_intake_root_without_a_destination_thread_is_refused() {
        let runtime = runtime();
        runtime.declare_discord_intake(Arc::new(Authority(AtomicBool::new(true))));
        let run = runtime.delegate_background(Role::Orchestrator, "intake".into(), intake_config());
        let error = runtime.wait(run).await.unwrap_err();
        assert!(error.to_string().contains(REFUSED), "{error}");
        assert!(runtime.list_agents().is_empty());
    }

    fn saved(config: &RunConfig) -> crate::restore::RunRestoreDescriptor {
        serde_json::from_value(json!({
            "role": "Orchestrator", "interactive": true, "keep_alive": true,
            "load_skills": [], "restorable": false, "non_restorable_reason": RENEWAL_REQUIRED,
            "project_root": config.project_root, "thread_id": THREAD,
            "discord_intake": config.purpose.discord_intake(),
            "tool_names": INTAKE_TOOLS
        }))
        .unwrap()
    }

    #[test]
    fn a_saved_intake_marker_restores_only_with_the_same_renewed_authority() {
        let runtime = runtime();
        runtime.declare_discord_intake(Arc::new(Authority(AtomicBool::new(true))));
        let config = intake_config();
        let mut descriptor = saved(&config);
        let verify = |descriptor: &crate::restore::RunRestoreDescriptor, config: &RunConfig| {
            runtime.verify_discord_intake_restore(
                Some(descriptor),
                config,
                Role::Orchestrator,
                None,
                Some(THREAD),
            )
        };
        assert!(matches!(verify(&descriptor, &config), Ok(true)));
        // The thread restored into must be the saved one, and the binding must name it.
        for thread in [None, Some("thread-other")] {
            assert!(
                runtime
                    .verify_discord_intake_restore(
                        Some(&descriptor),
                        &config,
                        Role::Orchestrator,
                        None,
                        thread,
                    )
                    .is_err(),
                "{thread:?}"
            );
        }
        // The marker never turns into ordinary authority.
        assert!(verify(&descriptor, &RunConfig::default()).is_err());
        assert!(
            verify(
                &descriptor,
                &RunConfig {
                    purpose: RunPurpose::DiscordIntake {
                        generation: generation(2)
                    },
                    ..config.clone()
                }
            )
            .is_err()
        );
        // A marker of the earlier layout reads as the legacy generation, which the host never
        // issues, so it matches no current intake and the saved conversation is not continued.
        descriptor.discord_intake = Some(IntakeGeneration::LEGACY);
        assert!(verify(&descriptor, &config).is_err());
        descriptor.discord_intake = config.purpose.discord_intake();
        assert!(
            verify(
                &descriptor,
                &RunConfig {
                    project_root: Some("/work/other".into()),
                    ..config.clone()
                }
            )
            .is_err()
        );
        // An ordinary saved run cannot be restored as an intake run.
        let ordinary = saved(&RunConfig::default());
        assert!(verify(&ordinary, &config).is_err());
        descriptor.tool_names.push("shell".into());
        assert!(verify(&descriptor, &config).is_err());
        descriptor.tool_names = INTAKE_TOOLS.iter().map(|tool| (*tool).to_owned()).collect();
        descriptor.non_restorable_reason = None;
        descriptor.restorable = true;
        assert!(verify(&descriptor, &config).is_err());
    }

    #[test]
    fn an_intake_run_cannot_be_escalated() {
        let runtime = runtime();
        let error = runtime
            .spawn_escalated_root(
                crate::EscalationMemo {
                    source_run_id: RunId::new(1),
                    original_request: String::new(),
                    findings: vec![],
                    files_touched: vec![],
                    blockers: vec![],
                    workspace_state: String::new(),
                    escalation_reason: String::new(),
                    suggested_next: String::new(),
                },
                &intake_config(),
                Default::default(),
                || {},
            )
            .unwrap_err();
        assert_eq!(error, REFUSED);
    }
}
