//! Base context preview: the inspector's sections must equal what runs actually send.

use crate::support;

use std::path::Path;
use std::sync::Arc;

use agents::Role;
use event_bus::{AgentRunPhase, EventBus};
use providers::{ContentBlock, FinishReason, Message, Role as MessageRole};
use runtime::base_context::{BaseContextRequest, ContextSectionKind, ContextSource};
use runtime::{
    AgentRuntime, ProjectTrust, RulesSettings, RulesSource, RunConfig, RunStore, SkillCatalogSource,
};
use sandbox::DirectSandbox;
use storage::{Storage, StorageConfig};
use tools::ToolExecutor;

use support::{ScriptedModel, text_response};

struct Fixture {
    user_dir: tempfile::TempDir,
    project: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            user_dir: tempfile::tempdir().unwrap(),
            project: tempfile::tempdir().unwrap(),
        };
        write(
            &fixture.user_dir.path().join("presets/role-worker.md"),
            "USER-WORKER-BASELINE",
        );
        write(
            &fixture.user_dir.path().join("AGENTS.md"),
            "USER-AGENTS-RULE",
        );
        write(
            &fixture.project.path().join("AGENTS.md"),
            "PROJECT-AGENTS-RULE",
        );
        fixture
    }

    fn runtime(&self, model: Arc<ScriptedModel>, trust: ProjectTrust) -> AgentRuntime {
        let bus = Arc::new(EventBus::new(64));
        let executor = Arc::new(
            ToolExecutor::with_standard_tools(
                Arc::clone(&bus),
                Arc::new(DirectSandbox::new_unchecked()),
            )
            .with_web_tools()
            .unwrap(),
        );
        let source = SkillCatalogSource::new(
            config::Config::default(),
            Some(self.user_dir.path().to_path_buf()),
            Vec::new(),
            Vec::new(),
            Arc::clone(&bus),
        );
        AgentRuntime::new(bus, executor, model)
            .with_skill_source(Arc::new(source))
            .with_project_rules(Arc::new(RulesSource::new(
                trust,
                RulesSettings::from(&config::RulesConfig::default()),
                None,
                Some(self.project.path().to_path_buf()),
                Some(self.user_dir.path().join("AGENTS.md")),
            )))
    }
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn system_texts(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .find(|message| message.role == MessageRole::System)
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn joined(report: &runtime::base_context::BaseContextReport, workspace: bool) -> String {
    report
        .sections
        .iter()
        .filter(|section| (section.kind == ContextSectionKind::Workspace) == workspace)
        .filter(|section| section.kind != ContextSectionKind::Memory)
        .map(|section| section.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

// Given: a runtime with presets, user AGENTS.md and a trusted project
// When: previewing the orchestrator and then running it
// Then: the preview sections join into the exact system message the model receives
#[tokio::test]
async fn preview_matches_the_system_message_a_run_sends() {
    let fixture = Fixture::new();
    for role in [Role::Orchestrator, Role::Worker] {
        let model = Arc::new(ScriptedModel::new([Ok(text_response(
            "done",
            FinishReason::Stop,
        ))]));
        let runtime = fixture.runtime(model.clone(), ProjectTrust::Approved);
        let report = runtime
            .preview_base_context(BaseContextRequest::new(role))
            .await
            .unwrap();

        let run = runtime.delegate_background(role, "TASK".into(), RunConfig::default());
        assert_eq!(runtime.wait(run).await, Ok(AgentRunPhase::Done));

        let observed = model.observed().await;
        let texts = system_texts(&observed[0]);
        assert_eq!(texts, [joined(&report, false), joined(&report, true)]);
        assert!(texts[0].contains("PROJECT-AGENTS-RULE"));
    }
}

// Given: a project with a declared allowed directory
// When: previewing and then running a Worker (read-write) and an Explorer (read-only)
// Then: the allowed directories section sits right before the workspace note and the
//       preview joins into the exact system message, with each role's access
#[tokio::test]
async fn preview_and_run_carry_the_same_allowed_directories_section() {
    let fixture = Fixture::new();
    let shared = tempfile::tempdir().unwrap();
    let shared_path = shared.path().canonicalize().unwrap();
    for (role, access) in [
        (Role::Worker, "read-write"),
        (Role::Explorer, "read-only"),
        (Role::Orchestrator, "read-only"),
    ] {
        let model = Arc::new(ScriptedModel::new([Ok(text_response(
            "done",
            FinishReason::Stop,
        ))]));
        let runtime = fixture.runtime(model.clone(), ProjectTrust::Approved);
        runtime.set_project_allowed_directories(
            fixture.project.path().to_path_buf(),
            vec![shared_path.clone()],
        );
        let report = runtime
            .preview_base_context(BaseContextRequest::new(role))
            .await
            .unwrap();
        let kinds: Vec<_> = report.sections.iter().map(|section| section.kind).collect();
        let allowed = kinds
            .iter()
            .position(|kind| *kind == ContextSectionKind::AllowedDirectories)
            .expect("allowed directories section");
        assert_eq!(kinds[allowed + 1], ContextSectionKind::Workspace);
        assert!(
            report.sections[allowed]
                .text
                .contains(&format!("* {} ({access})", shared_path.display()))
        );

        let section = &report.sections[allowed].text;
        // Only an Orchestrator's Workers get different access, so only it is told whose
        // access the labels describe.
        let orchestrator = role == Role::Orchestrator;
        assert_eq!(
            section.contains("Access labels describe this run's own permissions."),
            orchestrator
        );
        assert_eq!(
            section.matches("Delegated Workers").count(),
            usize::from(orchestrator)
        );
        if orchestrator {
            assert!(section.contains("Delegated Workers have read-write access to all of them."));
        }

        let run = runtime.delegate_background(role, "TASK".into(), RunConfig::default());
        assert_eq!(runtime.wait(run).await, Ok(AgentRunPhase::Done));

        let observed = model.observed().await;
        assert_eq!(
            system_texts(&observed[0]),
            [joined(&report, false), joined(&report, true)]
        );
    }
}

// Given: user overrides for the worker baseline and generic family
// When: previewing a worker
// Then: each preset section names the layer it was read from
#[tokio::test]
async fn preview_reports_where_each_preset_comes_from() {
    let fixture = Fixture::new();
    write(
        &fixture.user_dir.path().join("presets/family-generic.md"),
        "USER-GENERIC-FAMILY",
    );
    let runtime = fixture.runtime(Arc::new(ScriptedModel::new([])), ProjectTrust::Approved);
    let report = runtime
        .preview_base_context(BaseContextRequest {
            category: Some("deep".into()),
            ..BaseContextRequest::new(Role::Worker)
        })
        .await
        .unwrap();

    let source_of = |kind| {
        report
            .sections
            .iter()
            .find(|section| section.kind == kind)
            .map(|section| section.source.clone())
            .unwrap()
    };
    assert_eq!(
        source_of(ContextSectionKind::RoleBaseline),
        ContextSource::UserPreset {
            name: "role-worker".into(),
            path: fixture.user_dir.path().join("presets/role-worker.md"),
        }
    );
    assert_eq!(
        source_of(ContextSectionKind::ModelFamily),
        ContextSource::UserPreset {
            name: "family-generic".into(),
            path: fixture.user_dir.path().join("presets/family-generic.md"),
        }
    );
    assert_eq!(
        source_of(ContextSectionKind::CategoryOverlay),
        ContextSource::BundledPreset {
            name: "category-deep".into()
        }
    );
    assert!(
        report
            .sections
            .iter()
            .all(|section| section.kind != ContextSectionKind::IntentGate)
    );
    assert_eq!(
        report.total_tokens(),
        report.section_tokens() + report.tool_tokens()
    );
}

// Given: an untrusted project with an AGENTS.md
// When: previewing a delegated worker
// Then: the project rule and role-gated tools are listed as excluded with reasons
#[tokio::test]
async fn preview_lists_what_is_left_out_and_why() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime(Arc::new(ScriptedModel::new([])), ProjectTrust::Unapproved);
    let report = runtime
        .preview_base_context(BaseContextRequest {
            child: true,
            ..BaseContextRequest::new(Role::Worker)
        })
        .await
        .unwrap();

    let rules = report
        .sections
        .iter()
        .find(|section| section.kind == ContextSectionKind::Rules)
        .unwrap();
    assert!(rules.text.contains("USER-AGENTS-RULE"));
    assert!(!rules.text.contains("PROJECT-AGENTS-RULE"));
    let project_rule = fixture.project.path().join("AGENTS.md");
    assert!(
        report
            .exclusions
            .iter()
            .any(|item| item.item == project_rule.display().to_string())
    );

    let names: Vec<_> = report.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert!(names.contains(&"shell") && names.contains(&"edit"));
    let reason = |name: &str| {
        report
            .excluded_tools
            .iter()
            .find(|item| item.item == name)
            .map(|item| item.reason.as_str())
    };
    for excluded in ["delegate", "handoff_to_lane"] {
        assert!(!names.contains(&excluded));
        assert!(reason(excluded).is_some_and(|reason| !reason.is_empty()));
    }
}

// Given: run_js switched on with various scopes
// When: previewing runs of several roles and categories
// Then: run_js is listed only where a scope names the role (any category, or none)
// or the role with that category, and the role may use it at all
#[tokio::test]
async fn preview_offers_run_js_only_where_the_scopes_name_the_role_and_category() {
    let fixture = Fixture::new();
    let model = Arc::new(ScriptedModel::new([]));
    let runtime = fixture.runtime(model, ProjectTrust::Approved);
    let offered = |report: &runtime::base_context::BaseContextReport| {
        report.tools.iter().any(|tool| tool.name == "run_js")
    };
    let allowed = ["orchestrator", "multimodal_looker", "evaluator"];

    for (scopes, role, category, expected) in [
        (&["worker:deep"][..], Role::Worker, Some("deep"), true),
        (&["worker:deep"][..], Role::Worker, None, false),
        (&["worker:deep"][..], Role::Worker, Some("quick"), false),
        (&["worker"][..], Role::Worker, None, true),
        (&["worker"][..], Role::Worker, Some("quick"), true),
        (&["worker"][..], Role::Explorer, None, false),
        (&["explorer"][..], Role::Explorer, None, true),
        (
            &["reviewer:plan-review"][..],
            Role::Reviewer,
            Some("plan-review"),
            true,
        ),
        (&["reviewer:plan-review"][..], Role::Reviewer, None, false),
        (
            &["web_researcher", "planner", "advisor"][..],
            Role::Advisor,
            None,
            true,
        ),
        (&[][..], Role::Worker, Some("deep"), false),
        (&allowed[..], Role::Orchestrator, None, false),
        (&allowed[..], Role::Evaluator, None, false),
        (&allowed[..], Role::MultimodalLooker, None, false),
    ] {
        runtime.set_run_js_settings(config::RunJsConfig {
            enabled: true,
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            ..config::RunJsConfig::default()
        });
        let report = runtime
            .preview_base_context(BaseContextRequest {
                category: category.map(str::to_owned),
                ..BaseContextRequest::new(role)
            })
            .await
            .unwrap();
        assert_eq!(
            offered(&report),
            expected,
            "{scopes:?} for {role:?} {category:?}"
        );
    }

    // Switched off, no scope matters.
    runtime.set_run_js_settings(config::RunJsConfig {
        enabled: false,
        scopes: vec!["worker".into()],
        ..config::RunJsConfig::default()
    });
    let report = runtime
        .preview_base_context(BaseContextRequest::new(Role::Worker))
        .await
        .unwrap();
    assert!(!offered(&report));
}

// Given: a finished run with a run store
// When: reading its context view
// Then: the persisted history, model and visible tools are returned
#[tokio::test]
async fn run_view_returns_the_persisted_context() {
    let directory = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: directory.path().join("events.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let fixture = Fixture::new();
    let model = Arc::new(ScriptedModel::new([Ok(text_response(
        "done",
        FinishReason::Stop,
    ))]));
    let runtime = fixture
        .runtime(model, ProjectTrust::Approved)
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());

    let run = runtime.delegate_background(Role::Worker, "TASK".into(), RunConfig::default());
    assert_eq!(runtime.wait(run).await, Ok(AgentRunPhase::Done));

    let view = runtime.run_context_view(run).unwrap().unwrap();
    assert_eq!(view.role_name, "Worker");
    assert_eq!(view.checkpoint_phase, "Done");
    assert_eq!(view.selected_model.as_deref(), Some("scripted-worker"));
    assert!(view.tool_names.iter().any(|name| name == "shell"));
    assert_eq!(view.messages[0].role, MessageRole::System);
    assert!(
        view.messages
            .iter()
            .any(|message| message.role == MessageRole::User)
    );
}

// Given: a runtime with a lead Orchestrator and an opened independent lane root
// When: previewing base context for both the lead and the lane root
// Then: the lane-vs-delegate selection criteria (owned by the Orchestrator preset)
//       appear exactly once in each composed system prompt and are not restated by
//       the runtime guidance or the lane_open/delegate tool descriptions
#[tokio::test]
async fn orchestrator_lane_selection_criteria_appear_once_per_composed_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: directory.path().join("events.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let fixture = Fixture::new();
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response("lead idle", FinishReason::Stop)),
        Ok(text_response("lane idle", FinishReason::Stop)),
    ]));
    let runtime = fixture
        .runtime(model, ProjectTrust::Approved)
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());

    let lead = runtime
        .delegate_chat(
            "lead-thread",
            Role::Orchestrator,
            "LEAD".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..RunConfig::default()
            },
        )
        .unwrap();

    let lane = runtime
        .open_lane(
            lead,
            "lane-key",
            event_bus::LaneBrief {
                verification_requirements: Default::default(),
                objective: "independent lane".into(),
                inputs: vec![],
                deliverables: vec!["artifact".into()],
                acceptance_criteria: vec!["review".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: event_bus::LanePolicy::Attached,
            },
        )
        .unwrap();

    let lead_report = runtime
        .preview_base_context(BaseContextRequest {
            conversation: true,
            thread_id: Some("lead-thread".into()),
            ..BaseContextRequest::new(Role::Orchestrator)
        })
        .await
        .unwrap();
    let lane_report = runtime
        .preview_base_context(BaseContextRequest {
            conversation: true,
            thread_id: Some(lane.thread_id.clone()),
            ..BaseContextRequest::new(Role::Orchestrator)
        })
        .await
        .unwrap();

    let lead_system = [joined(&lead_report, false), joined(&lead_report, true)].join("\n\n");
    let lane_system = [joined(&lane_report, false), joined(&lane_report, true)].join("\n\n");

    // The criteria live in the shared Orchestrator preset: exactly once in each
    // composed prompt (the lane root reads it as conditional on lane_open), and
    // the runtime-composed guidance does not restate them.
    for criterion in [
        "lane_open が使えるとき（lane root では使えず、各ロールを delegate で調整する）",
        "ロール横断の計画・実装・レビュー、PR など独立した成果物、長時間作業、ユーザーとの直接対話は lane に開く",
        "単一ロールで完結し、必要な Reviewer の証跡でここで採否を判断できる作業だけを delegate する",
    ] {
        for (who, system) in [("lead", &lead_system), ("lane root", &lane_system)] {
            assert_eq!(
                system.matches(criterion).count(),
                1,
                "{who} prompt must contain criterion once: {criterion}"
            );
        }
    }
    for system in [&lead_system, &lane_system] {
        assert!(!system.contains("Choose delegate"));
        assert!(!system.contains("Choose lane_open"));
        assert!(!system.contains("cross-role planning"));
    }
    assert_eq!(
        lead_system
            .matches("A lane keeps running when this lead stops or finishes.")
            .count(),
        1
    );
    assert!(!lane_system.contains("A lane keeps running when this lead stops"));

    // Lane root sees only its lane-root guidance, without lane_open.
    assert_eq!(
        lane_system
            .matches("This is an independent lane root. Coordinate its Planner/Worker/Reviewer roles with delegate; lane_open is unavailable")
            .count(),
        1
    );
    assert!(!lead_system.contains("This is an independent lane root."));

    // Shared orchestrator preset applies once to both without contradictory or duplicate criteria.
    assert_eq!(
        lead_system
            .matches("委譲で複数担当の実装を調整するときは、実装委譲前に計画を委譲する")
            .count(),
        1
    );
    assert_eq!(
        lane_system
            .matches("委譲で複数担当の実装を調整するときは、実装委譲前に計画を委譲する")
            .count(),
        1
    );
    for retired in [
        "単一ロールで完結し、結果をその場で受け取って採否を判断できる作業に使う",
        "ロールをまたぐ調整はあなたが担う",
    ] {
        assert!(
            !lead_system.contains(retired),
            "lead contains retired: {retired}"
        );
        assert!(
            !lane_system.contains(retired),
            "lane contains retired: {retired}"
        );
    }

    // Tool schemas do not duplicate the selection criteria; lane_open is lead-only.
    let lead_lane_open = lead_report
        .tools
        .iter()
        .find(|tool| tool.name == "lane_open")
        .expect("lead has lane_open");
    let lead_delegate = lead_report
        .tools
        .iter()
        .find(|tool| tool.name == "delegate")
        .expect("lead has delegate");
    let lane_delegate = lane_report
        .tools
        .iter()
        .find(|tool| tool.name == "delegate")
        .expect("lane root has delegate");
    for desc in [
        &lead_lane_open.description,
        &lead_delegate.description,
        &lane_delegate.description,
    ] {
        for phrase in [
            "Choose lane_open",
            "Choose delegate",
            "cross-role",
            "ロール横断",
        ] {
            assert!(
                !desc.contains(phrase),
                "tool description restates criteria: {phrase}"
            );
        }
    }
    assert!(
        lane_report
            .tools
            .iter()
            .all(|tool| tool.name != "lane_open")
    );
    assert!(
        lane_report
            .tools
            .iter()
            .any(|tool| tool.name == "lane_report")
    );

    runtime.cancel(lane.root_run_id).unwrap();
    runtime.cancel(lead).unwrap();
}
