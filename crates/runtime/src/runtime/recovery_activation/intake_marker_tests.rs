//! A saved marker of one dedicated purpose never restores under another's authority, on the
//! history path ([`AgentRuntime::validate_history_restore`]) and on recovery activation.
use std::path::PathBuf;
use std::sync::{Arc, atomic::AtomicBool};

use event_bus::EventBus;
use serde_json::{Value, json};

use super::*;
use crate::discord_intake::{INTAKE_TOOLS, tests as discord};
use crate::github_intake::{GITHUB_INTAKE_TOOLS, tests as github};
use crate::quiesce::{RecoveryRecipe, ResumePolicy, RunRecoveryRecord};
use crate::restore::RunRestoreDescriptor;

struct NoProposals;
impl crate::setup::SetupProposalSink for NoProposals {
    fn prepare(
        &self,
        _: crate::setup::SetupCaller<'_>,
        _: Vec<crate::setup::SetupOverride>,
    ) -> Result<(), crate::setup::SetupProposalRejected> {
        Ok(())
    }
}

struct NoGuide;
#[async_trait::async_trait]
impl crate::setup::SetupGuideSource for NoGuide {
    async fn initial_reference(&self) -> String {
        String::new()
    }
}

/// A saved root and the authority its own service would present.
#[derive(Clone)]
struct Saved {
    descriptor: Value,
    authority: RunConfig,
}

impl Saved {
    fn marked(mut self, key: &str, value: Value) -> Self {
        self.descriptor[key] = value;
        self
    }

    fn presented(mut self, authority: RunConfig) -> Self {
        self.authority = authority;
        self
    }
}

fn saved(authority: RunConfig, thread: &str, extra: Value) -> Saved {
    let mut descriptor = json!({
        "role": "Orchestrator", "interactive": true, "keep_alive": true,
        "load_skills": [], "restorable": false,
        "project_root": authority.project_root, "thread_id": thread,
        "category": authority.category, "model_preference": authority.model_preference,
    });
    descriptor
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    Saved {
        descriptor,
        authority,
    }
}

fn verdicts(runtime: &AgentRuntime, case: &Saved) -> [Result<(), RuntimeError>; 2] {
    let descriptor: RunRestoreDescriptor = serde_json::from_value(case.descriptor.clone()).unwrap();
    let run = RunId::new(910);
    let record = storage::RunContextRecord {
        run_id: run.to_string(),
        role: descriptor.role.clone(),
        name: "root".into(),
        parent_run_id: None,
        config_json: case.descriptor.to_string(),
        messages_json: "[]".into(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Stopped".into(),
        restorable: descriptor.restorable,
        updated_at_ns: 1,
        host_inputs_json: "[]".into(),
    };
    let recovery = RunRecoveryRecord {
        version: 1,
        run_id: run,
        old_incarnation: "old".into(),
        intent_revision: 1,
        parent: None,
        root: run,
        thread: descriptor.thread_id.clone(),
        project: case.authority.project_root.clone(),
        role: descriptor.role.clone(),
        recipe: RecoveryRecipe {
            settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwned,
            goal_id: None,
            lane: None,
            descriptor: Some(descriptor.clone()),
        },
        clean_lane: None,
        waits: vec![],
        deliveries: vec![],
        next_message_id: 1,
        completion: None,
        completion_generation: None,
        idle_turn_observed: false,
        auto_wakes: 0,
        user_reset_generation: 0,
        input_ids: vec![],
    };
    [
        runtime.validate_history_restore(&record, &descriptor, &case.authority),
        runtime.validate_recovery_config(&recovery, &case.authority),
    ]
}

// Given: saved roots of each dedicated purpose and an ordinary one, with every authority
//        declared and current
// When: each is judged under its own authority, with a second marker, with another
//       generation and under another service's authority
// Then: on both restore paths only the unchanged ones under their own authority pass
#[test]
fn discord_and_github_markers_never_cross() {
    let workspace = tempfile::tempdir().unwrap();
    let workspace: PathBuf = workspace.path().canonicalize().unwrap();
    let bus = Arc::new(EventBus::new(16));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(crate::compose::UnconfiguredModel),
    );
    runtime.declare_setup(workspace.clone(), Arc::new(NoProposals), Arc::new(NoGuide));
    runtime.declare_discord_intake(Arc::new(discord::Authority(AtomicBool::new(true))));
    runtime.declare_github_intake(Arc::new(github::Authority(AtomicBool::new(true))));

    let binding = uuid::Uuid::from_u128(1);
    let setup = saved(
        RunConfig {
            project_root: Some(workspace),
            purpose: crate::RunPurpose::Setup { binding },
            model_preference: Some(
                serde_json::from_value(json!({"profile": "test", "model": "test"})).unwrap(),
            ),
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
        "thread-setup",
        json!({
            "role": "Worker", "setup_binding": binding,
            "non_restorable_reason": crate::setup::RENEWAL_REQUIRED,
            "tool_names": [crate::setup::PROPOSE],
        }),
    );
    let discord = saved(
        discord::intake_config(),
        discord::THREAD,
        json!({
            "discord_intake": discord::intake_config().purpose.discord_intake(),
            "non_restorable_reason": crate::discord_intake::RENEWAL_REQUIRED,
            "tool_names": INTAKE_TOOLS,
        }),
    );
    let github = saved(
        github::github_config(),
        github::THREAD,
        json!({
            "github_intake": github::generation(),
            "non_restorable_reason": crate::github_intake::RENEWAL_REQUIRED,
            "tool_names": GITHUB_INTAKE_TOOLS,
        }),
    );
    let ordinary_config = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let ordinary = saved(ordinary_config, "thread-chat", json!({"restorable": true}));

    for case in [&setup, &discord, &github, &ordinary] {
        for verdict in verdicts(&runtime, case) {
            verdict.unwrap();
        }
    }
    let other_generation = RunConfig {
        purpose: crate::RunPurpose::GithubIntake {
            generation: config::GithubGeneration::from_u64(4),
        },
        ..github::github_config()
    };
    let crossed = [
        setup.clone().marked("github_intake", json!(3)),
        discord.clone().marked("github_intake", json!(3)),
        github.clone().presented(other_generation),
        github.clone().presented(discord::intake_config()),
        discord.clone().presented(github::github_config()),
    ];
    for case in &crossed {
        for verdict in verdicts(&runtime, case) {
            assert!(verdict.is_err(), "{}", case.descriptor);
        }
    }
    // A marker of two purposes is refused as such, before either service's own check could
    // let the record through.
    for case in &crossed[..2] {
        for verdict in verdicts(&runtime, case) {
            let error = verdict.unwrap_err().to_string();
            assert!(error.contains(crate::github_intake::REFUSED), "{error}");
        }
    }
}
