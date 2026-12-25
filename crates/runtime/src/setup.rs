//! Host-owned setup authority and the only tool offered to a setup run.
use std::{path::Path, sync::Arc};

use providers::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{AgentRuntime, Role, RunConfig, RunId, RunPurpose, agent_loop::LoopState};

pub(crate) const PROPOSE: &str = "setup_propose_routing";
pub(crate) const RENEWAL_REQUIRED: &str = "setup_authority_renewal_required";
pub(crate) const START_AGAIN: &str =
    "Start a new Settings assistant conversation from Model Settings.";
const MAX_NAME: usize = 128;

/// Ownership evidence from the live runtime, not tool input.
pub struct SetupCaller<'a> {
    pub run: RunId,
    pub thread: &'a str,
    pub root: &'a Path,
    pub binding: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupOverride {
    pub role: String,
    pub provider: String,
    pub model: String,
}

/// The runtime can request a preview, but has no Settings read/save/resolve API.
#[derive(Debug)]
pub struct SetupProposalRejected;

pub trait SetupProposalSink: Send + Sync {
    fn prepare(
        &self,
        caller: SetupCaller<'_>,
        overrides: Vec<SetupOverride>,
    ) -> Result<(), SetupProposalRejected>;
}

/// Where a new setup conversation gets its model-routing reference. It takes no
/// input and has no authority; it is separate from [`SetupProposalSink`].
#[async_trait::async_trait]
pub trait SetupGuideSource: Send + Sync {
    /// The reference block put ahead of the first user message of a new setup
    /// conversation, or an empty string for none. It must always finish; the
    /// runtime calls it at most once per new conversation and never when a run
    /// is restored, resumed or handed off.
    async fn initial_reference(&self) -> String;
}

impl AgentRuntime {
    /// Declared by host composition before any root registrations or recovery.
    /// The host must validate the private workspace when issuing authority.
    pub fn declare_setup(
        &self,
        root: std::path::PathBuf,
        proposals: Arc<dyn SetupProposalSink>,
        guide: Arc<dyn SetupGuideSource>,
    ) {
        self.set_project_trust(root.clone(), crate::rules::ProjectTrust::Unapproved);
        let _ = self.shared.setup.set((root, proposals));
        let _ = self.shared.setup_guide.set(guide);
    }
}

/// The first user message of a new setup conversation: the host's reference
/// block, a blank line, then the request exactly as it was accepted.
pub(crate) fn with_reference(reference: &str, prompt: &str) -> String {
    if reference.is_empty() {
        prompt.to_owned()
    } else {
        format!("{reference}\n\n{prompt}")
    }
}

pub(crate) fn valid_config(config: &RunConfig, role: Role, parent: Option<RunId>) -> bool {
    config.purpose.setup_binding().is_some()
        && role == Role::Worker
        && parent.is_none()
        && config.lane_scope.is_none()
        && config.conversation
        && config.interactive
        && config.keep_alive
        && config
            .model_preference
            .as_ref()
            .is_some_and(|p| p.model.is_some())
        && config.category.is_none()
        && config.load_skills.is_empty()
        && config.allowed_skill_roots.is_empty()
        && config.initial_thread_goal.is_none()
        && config.memory.is_none()
        && !config.learning_internal
}

pub(crate) fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: "Prepare an initial routing proposal for the person's review. Does not save any settings.".into(),
        description_overridden: false,
        codex_nullable_closed_v1: false,
        input_schema: json!({
            "type": "object", "additionalProperties": false, "required": ["overrides"],
            "properties": { "overrides": {
                "type": "array", "maxItems": config::binding_change::INITIAL_ROLES.len(),
                "items": {"type":"object", "additionalProperties":false,
                    "required":["role", "provider", "model"], "properties": {
                        "role": {"type":"string", "enum":config::binding_change::INITIAL_ROLES},
                        "provider": {"type":"string", "minLength":1, "maxLength":MAX_NAME},
                        "model": {"type":"string", "minLength":1, "maxLength":MAX_NAME}
                    }
                }
            }}
        }),
    }
}

fn parse(input: Value) -> Option<Vec<SetupOverride>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Proposal {
        overrides: Vec<SetupOverride>,
    }
    if input.get("overrides")?.as_array()?.len() > config::binding_change::INITIAL_ROLES.len() {
        return None;
    }
    let proposal: Proposal = serde_json::from_value(input).ok()?;
    let mut roles = std::collections::BTreeSet::new();
    for item in &proposal.overrides {
        if !config::binding_change::INITIAL_ROLES.contains(&item.role.as_str())
            || !roles.insert(item.role.as_str())
            || [&item.provider, &item.model].iter().any(|s| {
                s.trim().is_empty() || s.len() > MAX_NAME || s.chars().any(char::is_control)
            })
        {
            return None;
        }
    }
    Some(proposal.overrides)
}

pub(crate) fn dispatch(
    state: &LoopState,
    runtime: &AgentRuntime,
    input: Value,
) -> crate::meta::DispatchResult {
    let Some(overrides) = parse(input) else {
        return crate::meta::error(
            "Invalid routing proposal. Use at most one override per default role.",
        );
    };
    match prepare(state, runtime, overrides) {
        Ok(()) => crate::meta::structured_success(
            json!({"status": "submitted for review", "saved": false}).to_string(),
        ),
        Err(SetupProposalRejected) => crate::meta::error(
            "The proposal could not be prepared. Check Model Settings or start a new setup conversation.",
        ),
    }
}

fn prepare(
    state: &LoopState,
    runtime: &AgentRuntime,
    overrides: Vec<SetupOverride>,
) -> Result<(), SetupProposalRejected> {
    let config = state.run_config();
    let (root, sink) = runtime.shared.setup.get().ok_or(SetupProposalRejected)?;
    let run = state.caller_run_id();
    runtime
        .validate_run_mutation(run)
        .map_err(|_| SetupProposalRejected)?;
    if !runtime
        .inspect_agent(run)
        .is_ok_and(|agent| agent.phase == event_bus::AgentRunPhase::Running)
    {
        return Err(SetupProposalRejected);
    }
    let thread = state.thread_id.as_deref().ok_or(SetupProposalRejected)?;
    let binding = config
        .purpose
        .setup_binding()
        .ok_or(SetupProposalRejected)?;
    let gate = runtime.shared.plan_authority.get(thread);
    let _gate = gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !valid_config(config, state.run_role(), state.task.parent)
        || config.project_root.as_deref() != Some(root.as_path())
        || runtime.goal_thread(run).as_deref() != Some(thread)
    {
        return Err(SetupProposalRejected);
    }
    {
        let runs = runtime
            .shared
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = runs.get(&run).ok_or(SetupProposalRejected)?;
        if !valid_config(&current.config, current.role, current.parent)
            || current.config.purpose != (RunPurpose::Setup { binding })
            || current.config.project_root.as_deref() != Some(root.as_path())
            || !Arc::ptr_eq(&current.mailbox, &state.task.mailbox)
        {
            return Err(SetupProposalRejected);
        }
    }
    sink.prepare(
        SetupCaller {
            run,
            thread,
            root,
            binding,
        },
        overrides,
    )
}

impl AgentRuntime {
    /// A stored marker identifies which authority must be renewed; it is not authority.
    pub(crate) fn verify_setup_restore(
        &self,
        descriptor: Option<&crate::restore::RunRestoreDescriptor>,
        config: &RunConfig,
        role: Role,
        parent: Option<RunId>,
    ) -> Result<bool, SetupProposalRejected> {
        self.shared
            .validate_setup_project(parent, role, config)
            .map_err(|_| SetupProposalRejected)?;
        let saved = descriptor.and_then(|d| d.setup_binding);
        if saved != config.purpose.setup_binding() {
            return Err(SetupProposalRejected);
        }
        if let Some(d) = descriptor.filter(|_| saved.is_some()) {
            if d.non_restorable_reason.as_deref() != Some(RENEWAL_REQUIRED)
                || d.restorable
                || d.parent_run_id.is_some()
                || d.role != Role::Worker.name()
                || d.thread_id.is_none()
                || config.project_root != d.project_root
                || config.model_preference != d.model_preference
                || d.mcp_snapshot
                    .as_ref()
                    .is_some_and(|snapshot| !snapshot.tools.is_empty())
                || d.tool_names.as_slice() != [PROPOSE]
            {
                return Err(SetupProposalRejected);
            }
            return Ok(true);
        }
        if descriptor.is_some_and(|d| d.non_restorable_reason.as_deref() == Some(RENEWAL_REQUIRED))
        {
            return Err(SetupProposalRejected);
        }
        Ok(false)
    }
}

impl AgentRuntime {
    pub fn setup_workspace(&self) -> Option<&Path> {
        self.shared.setup.get().map(|(root, _)| root.as_path())
    }

    /// Why a new run on the provider profile `profile` would be refused before it starts because
    /// the backend it would use is not set up (what the user is told), `None` when it can start.
    /// The same judgement the run's admission makes, asked before anything is created for it.
    pub fn new_run_setup_problem(&self, profile: &str) -> Option<String> {
        self.shared.model.new_run_setup_problem(profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposal_has_no_authority_fields_and_only_one_model_per_initial_role() {
        let item = json!({"role":"worker", "provider":"a", "model":"b"});
        assert!(parse(json!({"overrides":[item]})).is_some());
        assert!(parse(json!({"overrides":[item, item]})).is_none());
        assert!(parse(json!({"overrides":vec![item.clone(); 10]})).is_none());
        assert!(parse(json!({"overrides":[], "approved":true})).is_none());
        for (field, replacement) in [
            ("role", json!("not-a-role")),
            ("model", json!("x".repeat(129))),
            ("revision", json!("a")),
        ] {
            let mut invalid = item.clone();
            invalid[field] = replacement;
            assert!(parse(json!({"overrides":[invalid]})).is_none());
        }
        let spec = spec(PROPOSE);
        let items = &spec.input_schema["properties"]["overrides"]["items"];
        assert_eq!(items["additionalProperties"], false);
        assert!(items["properties"]["provider"].get("enum").is_none());
        assert!(items["properties"]["model"].get("enum").is_none());
    }

    #[test]
    fn proposal_tool_spec_bytes_and_role_enum_are_locked() {
        let spec = spec(PROPOSE);
        let actual = serde_json::to_string_pretty(&spec).unwrap() + "\n";
        crate::golden::assert_golden("setup_proposal_tool_spec.json", &actual);
        let overrides = &spec.input_schema["properties"]["overrides"];
        assert_eq!(overrides["maxItems"], 9);
        assert_eq!(
            overrides["items"]["properties"]["role"]["enum"],
            json!([
                "orchestrator",
                "explorer",
                "worker",
                "reviewer",
                "web_researcher",
                "planner",
                "advisor",
                "multimodal_looker",
                "evaluator"
            ])
        );
    }

    struct NeverPrepare;
    impl SetupProposalSink for NeverPrepare {
        fn prepare(
            &self,
            _: SetupCaller<'_>,
            _: Vec<SetupOverride>,
        ) -> Result<(), SetupProposalRejected> {
            panic!("invalid authority dispatched a proposal");
        }
    }

    struct NoGuide;
    #[async_trait::async_trait]
    impl SetupGuideSource for NoGuide {
        async fn initial_reference(&self) -> String {
            String::new()
        }
    }

    #[test]
    fn reference_goes_ahead_of_the_accepted_request_unchanged() {
        assert_eq!(with_reference("", "request"), "request");
        assert_eq!(with_reference("ref", "request\n"), "ref\n\nrequest\n");
    }

    fn runtime_setup() -> (tempfile::TempDir, AgentRuntime, RunConfig) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bus = Arc::new(event_bus::EventBus::new(32));
        let model = Arc::new(crate::compose::UnconfiguredModel);
        let runtime =
            AgentRuntime::new(bus.clone(), Arc::new(tools::ToolExecutor::new(bus)), model);
        runtime.declare_setup(root.clone(), Arc::new(NeverPrepare), Arc::new(NoGuide));
        let config = RunConfig {
            project_root: Some(root),
            purpose: RunPurpose::Setup {
                binding: Uuid::new_v4(),
            },
            interactive: true,
            keep_alive: true,
            conversation: true,
            model_preference: Some(crate::ModelPreference {
                profile: "fixture".into(),
                model: Some("preferred".into()),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            }),
            ..Default::default()
        };
        (dir, runtime, config)
    }

    #[tokio::test]
    async fn general_root_is_rejected_at_registration_in_the_reserved_workspace() {
        let (_dir, runtime, config) = runtime_setup();
        let run = runtime.delegate_background(
            Role::Worker,
            "not a setup run".into(),
            RunConfig {
                purpose: RunPurpose::General,
                ..config
            },
        );
        let error = runtime.wait(run).await.unwrap_err();
        assert!(error.to_string().contains(START_AGAIN));
        assert!(runtime.list_agents().is_empty());
    }

    #[test]
    fn saved_setup_requires_current_matching_id_root_and_model() {
        let (_dir, runtime, config) = runtime_setup();
        let mut saved: crate::restore::RunRestoreDescriptor = serde_json::from_value(json!({
            "role": "Worker", "interactive": true, "keep_alive": true,
            "load_skills": [], "restorable": false, "non_restorable_reason": RENEWAL_REQUIRED,
            "project_root":config.project_root, "model_preference":config.model_preference,
            "thread_id": "setup", "setup_binding": config.purpose.setup_binding(), "tool_names":[PROPOSE]
        })).unwrap();
        let verify = |saved: &crate::restore::RunRestoreDescriptor, config: &RunConfig| {
            runtime.verify_setup_restore(Some(saved), config, Role::Worker, None)
        };
        assert!(matches!(verify(&saved, &config), Ok(true)));
        assert!(verify(&saved, &RunConfig::default()).is_err());
        assert!(
            verify(
                &saved,
                &RunConfig {
                    project_root: None,
                    ..config.clone()
                }
            )
            .is_err()
        );
        assert!(
            verify(
                &saved,
                &RunConfig {
                    purpose: RunPurpose::Setup {
                        binding: Uuid::new_v4()
                    },
                    ..config.clone()
                }
            )
            .is_err()
        );
        saved.tool_names.push("shell".into());
        assert!(verify(&saved, &config).is_err());
        saved.setup_binding = None;
        saved.non_restorable_reason = None;
        assert!(verify(&saved, &config).is_err());
    }

    #[test]
    fn setup_policy_replaces_worker_permissions_and_requires_a_root() {
        let (_dir, _runtime, config) = runtime_setup();
        let policy = crate::ExecutionPolicy::for_role(Role::Worker).for_run_config(&config, true);
        assert_eq!(
            policy.capabilities.allowed_tools.iter().collect::<Vec<_>>(),
            vec![PROPOSE]
        );
        assert!(
            crate::ExecutionPolicy::for_role(Role::Worker)
                .for_run_config(&config, false)
                .authorize(PROPOSE)
                .is_err()
        );
        assert!(
            crate::ExecutionPolicy::for_role(Role::Worker)
                .for_run_config(&RunConfig::default(), true)
                .authorize(PROPOSE)
                .is_err()
        );
    }
}
