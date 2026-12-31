//! The chat paths of a GitHub intake, through the real command service. No build configures a
//! GitHub intake or registers its tools yet, so the host's answer, the authority and the tools
//! are doubles.

use std::path::Path;
use std::sync::Arc;

use event_bus::{EventBus, EventReceiver};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::github_intake::{
    GITHUB_INTAKE_TOOLS, GithubClaim, GithubIntakeAuthority, INTAKE_CATEGORY,
};
use runtime::{
    AgentInvocationContext, AgentModel, AgentRuntime, IntakeKind, ModelPreference,
    ModelPreferenceUpdate, Role, RunConfig, RunId, RunPurpose, RunStore, RuntimeError,
};
use storage::thread_root_start::StartKind;
use tokio::sync::mpsc;

use super::waiting;
use crate::commands::{
    ChatInput, CommandService, ComposerRole, ContinueInput, HostCommand, HostEvent, RejectKind,
    StopExpectation,
};

const THREAD: &str = "thread-github";

fn generation() -> config::GithubGeneration {
    config::GithubGeneration::from_u64(3)
}

struct Current;

impl GithubIntakeAuthority for Current {
    fn is_current(&self, claim: GithubClaim<'_>) -> bool {
        claim.thread == THREAD && claim.generation == generation()
    }
}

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

/// What one model request was made with.
#[derive(Debug)]
struct Sent {
    run: String,
    role: Role,
    category: Option<String>,
    tools: Vec<String>,
}

struct Recorder(mpsc::UnboundedSender<Sent>);

#[async_trait::async_trait]
impl AgentModel for Recorder {
    async fn complete(
        &self,
        context: &AgentInvocationContext,
        role: Role,
        _: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let mut tools: Vec<String> = tools.iter().map(|tool| tool.name.clone()).collect();
        tools.sort();
        let _ = self.0.send(Sent {
            run: context.run_id.clone(),
            role,
            category: context.category.clone(),
            tools,
        });
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "idle".into(),
                }],
            },
            usage: Default::default(),
            finish_reason: FinishReason::Stop,
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "intake-test".into()
    }
}

/// The database every core of one test starts over.
struct Disk {
    dir: tempfile::TempDir,
    storage: storage::Storage,
}

impl Disk {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = storage::Storage::open(Self::config(dir.path())).unwrap();
        Self { dir, storage }
    }

    fn config(dir: &Path) -> storage::StorageConfig {
        storage::StorageConfig {
            db_path: dir.join("events.db"),
            ..Default::default()
        }
    }

    fn intake(&self) -> RunConfig {
        RunConfig {
            project_root: Some(self.dir.path().into()),
            purpose: RunPurpose::GithubIntake {
                generation: generation(),
            },
            category: Some(INTAKE_CATEGORY.into()),
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        }
    }

    /// A core as a process start composes it: the authority declared and the three tools
    /// registered, and no intake configuration beyond the host's own. The service has no
    /// sidebar: the project check of a stored thread is not under test.
    fn core(&self) -> Core {
        let bus = Arc::new(EventBus::new(1024));
        let events = bus.subscribe();
        let mut executor = tools::ToolExecutor::new(bus.clone());
        for name in GITHUB_INTAKE_TOOLS {
            executor.register(Arc::new(Stub(name))).unwrap();
        }
        let (sender, sent) = mpsc::unbounded_channel();
        let runtime = AgentRuntime::new(bus, Arc::new(executor), Arc::new(Recorder(sender)))
            .with_run_store(
                RunStore::open(&Self::config(self.dir.path()), self.storage.handle()).unwrap(),
            );
        runtime.declare_github_intake(Arc::new(Current));
        let service = CommandService::new(runtime.clone(), tokio::runtime::Handle::current());
        Core {
            runtime,
            service,
            sent,
            events,
        }
    }

    /// A core whose host holds an intake of `kind` for the thread.
    fn host_core(&self, kind: IntakeKind) -> Core {
        let mut core = self.core();
        let config = self.intake();
        core.service
            .set_intake_config_for_test(Arc::new(move |thread| {
                (thread == THREAD).then(|| (kind, config.clone()))
            }));
        core
    }
}

struct Core {
    runtime: AgentRuntime,
    service: CommandService,
    sent: mpsc::UnboundedReceiver<Sent>,
    events: EventReceiver,
}

/// A message from the composer set to Worker: the host, not the composer, shapes an intake.
fn message(text: &str) -> ChatInput {
    ChatInput {
        submission_id: text.into(),
        project_root: None,
        composer_role: ComposerRole::Worker,
        attachments: Vec::new(),
        thread_id: THREAD.into(),
        text: text.into(),
        skills: Vec::new(),
        model_preference: ModelPreferenceUpdate::Keep,
        fork_seed: None,
        thread_review: None,
    }
}

fn send(text: &str) -> HostCommand {
    HostCommand::SendChat(message(text))
}

fn resume(automatic: bool) -> HostCommand {
    HostCommand::ContinueChat(ContinueInput {
        project_root: None,
        thread_id: THREAD.into(),
        composer_role: ComposerRole::Worker,
        automatic,
    })
}

fn accepted(events: &[HostEvent]) -> RunId {
    match events {
        [HostEvent::ChatAccepted { run_id, .. }] => run_id.parse().unwrap(),
        other => panic!("a single acceptance was expected: {other:?}"),
    }
}

fn rejected(events: &[HostEvent]) -> (RejectKind, &str) {
    match events {
        [HostEvent::ChatRejected { kind, reason, .. }] => (*kind, reason),
        other => panic!("a single rejection was expected: {other:?}"),
    }
}

async fn stop(core: &mut Core, run: RunId) {
    core.service.submit_authorized(HostCommand::StopChat {
        thread_id: THREAD.into(),
        expected_root: run.to_string(),
        expected: StopExpectation::RootOnly,
    });
    core.runtime.wait(run).await.unwrap();
}

fn assert_intake_request(sent: &Sent, run: RunId) {
    assert_eq!(sent.run, run.to_string());
    assert_eq!(sent.role, Role::Orchestrator);
    assert_eq!(sent.category.as_deref(), Some("intake"));
    assert_eq!(
        sent.tools,
        ["github_comment", "github_propose_work", "github_read"]
    );
}

fn record(runtime: &AgentRuntime, run: RunId) -> storage::RunContextRecord {
    runtime
        .with_storage_reader(|db| db.run_context(&run.to_string()))
        .unwrap()
        .unwrap()
        .unwrap()
}

fn descriptor(record: &storage::RunContextRecord) -> serde_json::Value {
    serde_json::from_str(&record.config_json).unwrap()
}

/// Send the first message of the thread and see its turn through.
async fn started(core: &mut Core) -> RunId {
    let run = accepted(&core.service.submit_authorized(send("first")));
    waiting(&mut core.events, run).await;
    assert_intake_request(&core.sent.try_recv().unwrap(), run);
    run
}

// Given: a host that holds a GitHub intake for the thread
// When: the owner starts it, continues it live, changes the model, stops it and resumes it in
//       a new core
// Then: every request keeps the intake category and its three tools, a live model change is
//       refused as for any intake, and a saved catalog that is not the three tools is not resumed
#[tokio::test]
async fn chat_new_live_cold_keep_intake_category() {
    let disk = Disk::new();
    let mut live = disk.host_core(IntakeKind::Github);
    let run = started(&mut live).await;
    assert_eq!(
        live.runtime
            .with_storage_reader(|db| db.thread_root_starts(THREAD))
            .unwrap()
            .unwrap()
            .iter()
            .map(storage::thread_root_start::ThreadRootStart::kind)
            .collect::<Vec<_>>(),
        [StartKind::GithubIntake]
    );

    assert_eq!(
        accepted(&live.service.submit_authorized(send("second"))),
        run
    );
    waiting(&mut live.events, run).await;
    assert_intake_request(&live.sent.try_recv().unwrap(), run);

    let other_model = ModelPreferenceUpdate::explicit(ModelPreference {
        profile: "other".into(),
        model: None,
        speed: Default::default(),
        daybreak: Default::default(),
        reasoning_effort: None,
    });
    let events = live
        .service
        .submit_authorized(HostCommand::SendChat(ChatInput {
            model_preference: other_model,
            ..message("third")
        }));
    let (_, reason) = rejected(&events);
    assert!(
        reason.contains("Start a new Settings assistant conversation"),
        "the refusal every intake gives: {reason}"
    );
    assert!(live.sent.try_recv().is_err());

    stop(&mut live, run).await;
    let saved = record(&live.runtime, run);
    assert_eq!(descriptor(&saved)["category"], "intake");
    assert_eq!(descriptor(&saved)["github_intake"], 3);
    drop(live);

    let missing: fn(&mut Vec<serde_json::Value>) = |tools| {
        tools.pop();
    };
    let extra: fn(&mut Vec<serde_json::Value>) = |tools| tools.push("shell".into());
    for change in [missing, extra] {
        let mut changed = descriptor(&saved);
        change(changed["tool_names"].as_array_mut().unwrap());
        disk.storage
            .handle()
            .upsert_run_context(&storage::RunContextRecord {
                config_json: changed.to_string(),
                ..saved.clone()
            })
            .unwrap();
        let mut cold = disk.host_core(IntakeKind::Github);
        let events = cold.service.submit_authorized(resume(false));
        let (_, reason) = rejected(&events);
        assert!(reason.contains("A GitHub intake conversation"), "{reason}");
        assert!(cold.sent.try_recv().is_err());
    }
    disk.storage.handle().upsert_run_context(&saved).unwrap();

    let mut cold = disk.host_core(IntakeKind::Github);
    assert_eq!(
        accepted(&cold.service.submit_authorized(resume(false))),
        run
    );
    waiting(&mut cold.events, run).await;
    while let Ok(sent) = cold.sent.try_recv() {
        assert_intake_request(&sent, run);
    }
    assert_eq!(
        accepted(&cold.service.submit_authorized(send("after restart"))),
        run
    );
    waiting(&mut cold.events, run).await;
    assert_intake_request(&cold.sent.try_recv().unwrap(), run);
    let resumed = descriptor(&record(&cold.runtime, run));
    assert_eq!(resumed["category"], "intake");
    assert_eq!(resumed["github_intake"], 3);
}

// Given: a host that holds an intake of either service for the thread
// When: an automatic continuation, a fork or attached skills arrive
// Then: each is refused in that service's words and nothing is started
#[tokio::test]
async fn github_kind_refuses_automatic_resume_fork_skills() {
    let cases = [
        (
            IntakeKind::Github,
            "The GitHub intake conversation is started or resumed by the owner only",
        ),
        (
            IntakeKind::Discord,
            "The Discord intake conversation is started or resumed by the owner only",
        ),
    ];
    for (kind, words) in cases {
        let disk = Disk::new();
        let mut core = disk.host_core(kind);
        let commands = [
            resume(true),
            HostCommand::SendChat(ChatInput {
                fork_seed: Some(runtime::ChatForkSeed {
                    source_run_id: "run-1".into(),
                    context_len: 1,
                }),
                ..message("fork")
            }),
            HostCommand::SendChat(ChatInput {
                skills: vec!["skill".into()],
                ..message("skills")
            }),
        ];
        for command in commands {
            let events = core.service.submit_authorized(command);
            assert_eq!(rejected(&events), (RejectKind::Fenced, words));
        }
        assert_eq!(core.runtime.latest_chat_run(THREAD).unwrap(), None);
        assert!(core.sent.try_recv().is_err());
    }
}

// Given: a saved GitHub intake and a core whose only intake source is the host's own
// When: the owner resumes the thread
// Then: that source holds no GitHub intake and nothing resumes it, while the saved records
//       still name the run a GitHub intake's
#[tokio::test]
async fn production_intake_config_source_is_discord_only() {
    let disk = Disk::new();
    let mut live = disk.host_core(IntakeKind::Github);
    let run = started(&mut live).await;
    stop(&mut live, run).await;
    drop(live);

    let mut cold = disk.core();
    // The host's own source is found beside the sidebar.
    let source = CommandService::new(cold.runtime.clone(), tokio::runtime::Handle::current())
        .with_sidebar_path(disk.dir.path().join("sidebar.json"));
    assert!(source.intake_config(THREAD).is_none());
    let events = cold.service.submit_authorized(resume(false));
    let (_, reason) = rejected(&events);
    assert!(reason.contains("A GitHub intake conversation"), "{reason}");
    assert!(cold.sent.try_recv().is_err());

    assert_eq!(
        crate::discord::host::recorded_starts(&cold.runtime, THREAD),
        Some(vec![(run.to_string(), StartKind::GithubIntake)])
    );
    assert_eq!(
        crate::discord::host::saved_start_kind(&cold.runtime, &run.to_string()),
        StartKind::GithubIntake
    );
}
