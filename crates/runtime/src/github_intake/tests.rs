use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use event_bus::EventBus;

use super::*;
use crate::ExecutionPolicy;

pub(crate) const THREAD: &str = "thread-github";

/// Current only while `0` is set and only for the one intake thread.
pub(crate) struct Authority(pub(crate) AtomicBool);

impl GithubIntakeAuthority for Authority {
    fn is_current(&self, claim: GithubClaim<'_>) -> bool {
        self.0.load(Ordering::SeqCst) && claim.thread == THREAD
    }
}

pub(crate) fn generation() -> GithubGeneration {
    GithubGeneration::from_u64(3)
}

pub(crate) fn github_config() -> RunConfig {
    RunConfig {
        project_root: Some("/work/project".into()),
        purpose: RunPurpose::GithubIntake {
            generation: generation(),
        },
        category: Some(INTAKE_CATEGORY.into()),
        interactive: true,
        keep_alive: true,
        conversation: true,
        ..Default::default()
    }
}

/// Stands for a registered GitHub tool: a name in the catalog that does nothing.
struct Stub(&'static str);

#[async_trait::async_trait]
impl tools::Tool for Stub {
    fn name(&self) -> &str {
        self.0
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    fn permissions(&self) -> tools::Permissions {
        tools::Permissions::read_only()
    }

    async fn execute(&self, _: serde_json::Value) -> Result<tools::ToolResult, tools::ToolError> {
        Ok(tools::ToolResult::success("stub"))
    }
}

/// The registry a build that offers the GitHub tools would have; no build registers them yet.
pub(crate) fn stub_executor(bus: Arc<EventBus>) -> tools::ToolExecutor {
    stub_executor_with_tools(
        bus,
        Arc::new(Stub(GITHUB_READ)),
        Arc::new(Stub(GITHUB_COMMENT)),
    )
}

/// [`stub_executor`] with `read` and `comment` as those two tools.
pub(crate) fn stub_executor_with_tools(
    bus: Arc<EventBus>,
    read: Arc<dyn tools::Tool>,
    comment: Arc<dyn tools::Tool>,
) -> tools::ToolExecutor {
    let mut executor = tools::ToolExecutor::new(bus);
    executor
        .register(Arc::new(Stub(GITHUB_PROPOSE_WORK)))
        .unwrap();
    executor.register(read).unwrap();
    executor.register(comment).unwrap();
    executor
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
fn github_intake_policy_allows_exactly_three_names() {
    assert_eq!(
        tools_of(Role::Orchestrator, &github_config(), true),
        ["github_comment", "github_propose_work", "github_read"]
    );
}

#[test]
fn invalid_github_intake_shapes_get_no_tools() {
    let base = github_config;
    let changed: [fn(&mut RunConfig); 8] = [
        |config| config.category = None,
        |config| config.category = Some("conversation".into()),
        |config| config.conversation = false,
        |config| config.interactive = false,
        |config| config.keep_alive = false,
        |config| config.project_root = None,
        |config| config.load_skills = vec!["skill".into()],
        |config| config.lane_scope = Some(event_bus::lane::LaneScope::Lane),
    ];
    let mut invalid = vec![
        (Role::Orchestrator, base(), false),
        (Role::Worker, base(), true),
        (Role::Explorer, base(), true),
    ];
    invalid.extend(changed.map(|change| {
        let mut config = base();
        change(&mut config);
        (Role::Orchestrator, config, true)
    }));
    for (role, config, root) in invalid {
        assert!(
            tools_of(role, &config, root).is_empty(),
            "{role:?} root={root} {config:?}"
        );
    }
}

#[test]
fn ordinary_runs_never_gain_github_names() {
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
            RunConfig {
                conversation: true,
                category: Some(INTAKE_CATEGORY.into()),
                ..Default::default()
            },
        ] {
            for root in [true, false] {
                let tools = tools_of(role, &config, root);
                assert!(
                    !tools
                        .iter()
                        .any(|tool| GITHUB_INTAKE_TOOLS.contains(&tool.as_str()))
                );
            }
        }
    }
}
