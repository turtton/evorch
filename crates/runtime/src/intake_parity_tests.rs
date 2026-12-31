//! The effective catalog and first System of each run kind that existed before the GitHub
//! intake. The golden files were written by this module on `main` at `c60a58e3`, before the
//! intake work, so a new run class changes none of them. The prompt catalog is a stand-in:
//! what is pinned is which parts the host puts together, not the wording of a preset.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use event_bus::EventBus;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::discord_intake::{DiscordIntakeAuthority, IntakeClaim};
use crate::{
    AgentModel, AgentRuntime, Role, RunConfig, RunPurpose, RuntimeError, SystemPromptCatalog,
};

/// Hands every request of a run to the test and ends the turn.
struct Capture(mpsc::UnboundedSender<(String, Value)>);

#[async_trait::async_trait]
impl AgentModel for Capture {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        _: Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        let mut system: Vec<String> = messages
            .iter()
            .filter(|message| message.role == providers::Role::System)
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                providers::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .flat_map(str::lines)
            .map(str::to_owned)
            .collect();
        // The intent gate is preset text: only where it stands is part of the composition.
        if let Some(start) = system.iter().position(|line| line == "## Intent Gate")
            && let Some(end) = system
                .iter()
                .position(|line| line == "<!-- keyTriggers END -->")
        {
            system.splice(start..=end, ["<intent gate>".to_owned()]);
        }
        let tools: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        let _ = self.0.send((
            context.run_id.clone(),
            json!({ "tools": tools, "system": system }),
        ));
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "done".into(),
                }],
            },
            finish_reason: providers::FinishReason::Stop,
            usage: providers::Usage::default(),
        })
    }
}

struct Harness {
    runtime: AgentRuntime,
    sent: mpsc::UnboundedReceiver<(String, Value)>,
    _storage: storage::Storage,
    _dir: test_socket_dir::SplitDir,
}

impl Harness {
    fn new() -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let config = storage::StorageConfig {
            db_path: dir.path().join("parity.sqlite3"),
            ..storage::StorageConfig::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(128));
        let executor = tools::ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        );
        let (sender, sent) = mpsc::unbounded_channel();
        let runtime = AgentRuntime::new(bus, Arc::new(executor), Arc::new(Capture(sender)))
            .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap())
            .with_system_prompts(Arc::new(catalog()));
        Self {
            runtime,
            sent,
            _storage: storage,
            _dir: dir,
        }
    }

    /// The first request of `run`; requests of other runs are passed over.
    async fn first_request(&mut self, run: crate::RunId) -> Value {
        loop {
            let (sender, request) = self.sent.recv().await.expect("the model is alive");
            if sender == run.to_string() {
                return request;
            }
        }
    }
}

fn catalog() -> SystemPromptCatalog {
    let mut builder = SystemPromptCatalog::builder();
    for role in [
        Role::Orchestrator,
        Role::Explorer,
        Role::Worker,
        Role::Reviewer,
    ] {
        builder = builder.role_baseline(role, format!("{}-BASELINE", role.name()));
    }
    for family in [
        "claude",
        "openai-reasoning",
        "gpt",
        "gemini",
        "kimi",
        "generic",
    ] {
        builder = builder.family_section(format!("family-{family}"), family);
    }
    builder
        .category_overlay("conversation", "CONVERSATION-OVERLAY")
        .build()
        .unwrap()
}

fn chat() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        conversation: true,
        ..RunConfig::default()
    }
}

struct Authority(AtomicBool);

impl DiscordIntakeAuthority for Authority {
    fn is_current(&self, _: IntakeClaim<'_>) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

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

#[tokio::test]
async fn existing_run_kinds_effective_catalog_and_system_unchanged() {
    let mut kinds = serde_json::Map::new();

    let mut harness = Harness::new();
    let root = harness
        .runtime
        .delegate_background(Role::Orchestrator, "hi".into(), chat());
    kinds.insert(
        "orchestrator root".into(),
        harness.first_request(root).await,
    );
    for (kind, role) in [
        ("delegated worker", Role::Worker),
        ("delegated reviewer", Role::Reviewer),
    ] {
        let child = harness
            .runtime
            .delegate_background_as_child(root, role, "hi", RunConfig::default())
            .unwrap();
        kinds.insert(kind.into(), harness.first_request(child).await);
    }

    let mut harness = Harness::new();
    let run = harness.runtime.delegate_background(
        Role::Worker,
        "hi".into(),
        RunConfig {
            category: Some("conversation".into()),
            ..chat()
        },
    );
    kinds.insert(
        "conversation worker root".into(),
        harness.first_request(run).await,
    );

    let mut harness = Harness::new();
    let workspace = harness._dir.path().canonicalize().unwrap();
    harness
        .runtime
        .declare_setup(workspace.clone(), Arc::new(NoProposals), Arc::new(NoGuide));
    let run = harness.runtime.delegate_background(
        Role::Worker,
        "hi".into(),
        RunConfig {
            project_root: Some(workspace),
            purpose: RunPurpose::Setup {
                binding: uuid::Uuid::nil(),
            },
            model_preference: Some(
                serde_json::from_value(json!({ "profile": "test", "model": "test" })).unwrap(),
            ),
            ..chat()
        },
    );
    kinds.insert("setup root".into(), harness.first_request(run).await);

    let mut harness = Harness::new();
    let run = harness.runtime.delegate_background(
        Role::Orchestrator,
        "hi".into(),
        RunConfig {
            lane_scope: Some(event_bus::lane::LaneScope::Lane),
            ..chat()
        },
    );
    kinds.insert("lane root".into(), harness.first_request(run).await);

    let actual = serde_json::to_string_pretty(&Value::Object(kinds)).unwrap() + "\n";
    crate::golden::assert_golden("existing_run_kinds_catalog_and_system.json", &actual);
}

#[tokio::test]
async fn discord_intake_system_bytes_unchanged() {
    let mut harness = Harness::new();
    harness
        .runtime
        .declare_discord_intake(Arc::new(Authority(AtomicBool::new(true))));
    let run = harness
        .runtime
        .delegate_chat(
            "thread-intake",
            Role::Orchestrator,
            "hi".into(),
            RunConfig {
                project_root: Some("/work/project".into()),
                purpose: RunPurpose::DiscordIntake {
                    generation: config::IntakeGeneration::new(7, 1),
                },
                ..chat()
            },
        )
        .unwrap();
    let actual = serde_json::to_string_pretty(&harness.first_request(run).await).unwrap() + "\n";
    crate::golden::assert_golden("discord_intake_catalog_and_system.json", &actual);
}
