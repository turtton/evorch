//! A GitHub intake root from its first input to a restore. No build registers the GitHub
//! tools yet, so the runs that need them use the stubs of [`stub_executor`].
use std::sync::OnceLock;

use config::GithubGeneration;
use providers::{ChatResponse, Message, ToolSpec};
use storage::thread_root_start::StartKind;
use tokio::sync::mpsc;

use super::resume::wait_for_waiting;
use super::root_start::{GateModel, starts};
use super::*;
use crate::RunPurpose;
use crate::github_intake::{
    GITHUB_INTAKE_TOOLS, GithubClaim, GithubIntakeAuthority, REFUSED,
    tests::{Authority, THREAD, generation, github_config, stub_executor},
};

const PROMPT: &str = "prompt-github";
const CHAT: &str = "chat-thread";

struct Sent {
    run: String,
    tools: Vec<String>,
    messages: Vec<Message>,
}

impl Sent {
    fn text(&self, role: Option<providers::Role>) -> String {
        self.messages
            .iter()
            .filter(|message| role.as_ref().is_none_or(|role| message.role == *role))
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                providers::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Hands every request to the test and ends the turn.
struct Recorder(mpsc::UnboundedSender<Sent>);

#[async_trait::async_trait]
impl AgentModel for Recorder {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let mut names: Vec<String> = tools.iter().map(|tool| tool.name.clone()).collect();
        names.sort();
        let _ = self.0.send(Sent {
            run: context.run_id.clone(),
            tools: names,
            messages: messages.to_vec(),
        });
        CompletingModel
            .complete(context, role, messages, tools)
            .await
    }
}

fn recorder() -> (Arc<Recorder>, mpsc::UnboundedReceiver<Sent>) {
    let (sender, sent) = mpsc::unbounded_channel();
    (Arc::new(Recorder(sender)), sent)
}

/// A runtime over the database in `dir`: the one a start begins in, or one after a restart.
fn runtime_on(
    dir: &std::path::Path,
    storage: &storage::Storage,
    model: Arc<dyn AgentModel>,
) -> AgentRuntime {
    let config = storage::StorageConfig {
        db_path: dir.join("goal.sqlite3"),
        ..storage::StorageConfig::default()
    };
    let bus = Arc::new(EventBus::new(128));
    AgentRuntime::new(bus.clone(), Arc::new(stub_executor(bus)), model)
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap())
}

fn fixture_with(model: Arc<dyn AgentModel>) -> Fixture {
    let dir = test_socket_dir::SplitDir::new();
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: dir.path().join("goal.sqlite3"),
        ..storage::StorageConfig::default()
    })
    .unwrap();
    let runtime = runtime_on(dir.path(), &storage, model);
    Fixture {
        runtime,
        storage,
        _dir: dir,
    }
}

fn restarted(fixture: &Fixture, model: Arc<dyn AgentModel>) -> AgentRuntime {
    runtime_on(fixture._dir.path(), &fixture.storage, model)
}

fn declare(runtime: &AgentRuntime, current: bool) -> Arc<Authority> {
    let authority = Arc::new(Authority(AtomicBool::new(current)));
    runtime.declare_github_intake(authority.clone());
    authority
}

fn start_with(runtime: &AgentRuntime, prompt: &str, config: RunConfig) -> RunId {
    runtime
        .delegate_chat(
            THREAD,
            Role::Orchestrator,
            "hi".into(),
            RunConfig {
                initial_prompt_id: Some(prompt.into()),
                ..config
            },
        )
        .unwrap()
}

fn start(runtime: &AgentRuntime) -> RunId {
    start_with(runtime, PROMPT, github_config())
}

fn saved_record(runtime: &AgentRuntime, run: RunId) -> storage::RunContextRecord {
    runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap()
}

fn descriptor_of(record: &storage::RunContextRecord) -> RunRestoreDescriptor {
    serde_json::from_str(&record.config_json).unwrap()
}

/// A GitHub intake root that had one turn and was stopped, and its first request.
async fn stopped_intake() -> (Fixture, RunId, Sent) {
    let (model, mut sent) = recorder();
    let fixture = fixture_with(model);
    declare(&fixture.runtime, true);
    let run = start(&fixture.runtime);
    wait_for_waiting(&fixture.runtime, run).await;
    let first = sent.recv().await.unwrap();
    fixture
        .runtime
        .stop(run, crate::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Stopped
    );
    (fixture, run, first)
}

fn refusal(result: Result<(), RuntimeError>) -> String {
    match result {
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::UnsupportedConfig(reason),
            ..
        }) => reason,
        other => panic!("expected a refused restore, got {other:?}"),
    }
}

// Given: a GitHub intake started in a runtime that registers no GitHub tool
// When: its first request is sent
// Then: it is offered nothing at all
#[tokio::test]
async fn github_intake_effective_tools_empty_without_registered_tools() {
    let (model, mut sent) = recorder();
    let fixture = Fixture::with_model(model);
    declare(&fixture.runtime, true);
    let run = start(&fixture.runtime);
    wait_for_waiting(&fixture.runtime, run).await;
    assert_eq!(sent.recv().await.unwrap().tools, Vec::<String>::new());
}

// Given: no declared GitHub authority
// When: a GitHub intake's first input is submitted
// Then: the accepted input is dropped as unverified, the start settles and nothing is sent
#[tokio::test]
async fn admission_refused_without_declared_authority() {
    let (model, mut sent) = recorder();
    let fixture = fixture_with(model);
    let run = start(&fixture.runtime);
    let error = fixture.runtime.wait(run).await.unwrap_err();
    assert!(error.to_string().contains(REFUSED), "{error}");
    let receipts = fixture
        .runtime
        .host_input_receipts(&[PROMPT.to_string()])
        .unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].status, storage::HostInputStatus::Dropped);
    assert_eq!(
        receipts[0].reason.as_deref(),
        Some(storage::INTAKE_UNVERIFIED)
    );
    assert!(sent.try_recv().is_err());
}

// Given: a declared authority
// When: it says the intake is not current, then that it is
// Then: the start is refused, then accepted with exactly the three tools, and the caller of a
//       tool is known only while the authority holds the intake on that thread
#[tokio::test]
async fn admission_follows_authority_current_flag() {
    let (model, mut sent) = recorder();
    let fixture = fixture_with(model);
    let runtime = &fixture.runtime;
    let authority = declare(runtime, false);
    let refused = start(runtime);
    runtime.wait(refused).await.unwrap_err();
    assert!(sent.try_recv().is_err());

    authority.0.store(true, Ordering::SeqCst);
    let run = start_with(runtime, "prompt-second", github_config());
    wait_for_waiting(runtime, run).await;
    assert_eq!(sent.recv().await.unwrap().tools, GITHUB_INTAKE_TOOLS);
    assert_eq!(
        runtime.github_intake_caller(run, THREAD),
        Some(generation())
    );
    assert_eq!(runtime.github_intake_caller(run, "thread-other"), None);
    authority.0.store(false, Ordering::SeqCst);
    assert_eq!(runtime.github_intake_caller(run, THREAD), None);
}

/// Reads the saved state through the lower layer while the caller holds the admissions, as an
/// authority may.
struct ReadingAuthority {
    runtime: OnceLock<AgentRuntime>,
    read: Mutex<Vec<Result<Option<GithubGeneration>, ()>>>,
}

impl ReadingAuthority {
    fn declare(runtime: &AgentRuntime) -> Arc<Self> {
        let authority = Arc::new(Self {
            runtime: OnceLock::new(),
            read: Mutex::default(),
        });
        authority.runtime.set(runtime.clone()).ok().unwrap();
        runtime.declare_github_intake(authority.clone());
        authority
    }

    fn take(&self) -> Vec<Result<Option<GithubGeneration>, ()>> {
        std::mem::take(&mut self.read.lock().unwrap())
    }
}

impl GithubIntakeAuthority for ReadingAuthority {
    fn is_current(&self, claim: GithubClaim<'_>) -> bool {
        let runtime = self.runtime.get().unwrap();
        if matches!(
            runtime.shared.admissions.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ) {
            for start in starts(runtime, claim.thread) {
                let run = start.run_id.parse().unwrap();
                let marker = runtime.saved_github_intake_marker(run);
                self.read.lock().unwrap().push(marker);
            }
        }
        true
    }
}

// Given: an authority that reads the saved generation of the thread's roots
// When: an intake is started, and later restored by a new runtime
// Then: the final registration ran the read both times and finished: nothing saved at the
//       start, the saved generation at the restore
#[tokio::test]
async fn authority_on_final_registration_path_uses_lower_reader() {
    let (model, _sent) = recorder();
    let fixture = fixture_with(model);
    let authority = ReadingAuthority::declare(&fixture.runtime);
    let run = start(&fixture.runtime);
    wait_for_waiting(&fixture.runtime, run).await;
    let read = authority.take();
    assert!(!read.is_empty());
    assert!(read.iter().all(|marker| *marker == Ok(None)), "{read:?}");
    fixture
        .runtime
        .stop(run, crate::StopScope::SelfOnly)
        .unwrap();
    fixture.runtime.wait(run).await.unwrap();
    let saved = descriptor_of(&saved_record(&fixture.runtime, run)).github_intake;
    assert_eq!(saved, Some(generation()));

    let (model, _sent) = recorder();
    let runtime = restarted(&fixture, model);
    let authority = ReadingAuthority::declare(&runtime);
    runtime.resume_chat(run, github_config()).unwrap();
    wait_for_waiting(&runtime, run).await;
    let read = authority.take();
    assert!(read.contains(&Ok(saved)), "{read:?}");
}

// Given: an authority that stops holding the intake between acceptance and registration
// When: the registration is judged
// Then: the input is dropped as unverified, the record still says GitHub intake, and the start
//       may be made again
#[tokio::test]
async fn final_registration_refusal_keeps_github_start_kind() {
    let model = GateModel::new(true);
    let fixture = fixture_with(model.clone());
    let authority = declare(&fixture.runtime, true);
    let run = start(&fixture.runtime);
    model.entered.notified().await;
    authority.0.store(false, Ordering::SeqCst);
    model.gate.add_permits(1);
    let error = fixture.runtime.wait(run).await.unwrap_err();
    assert!(error.to_string().contains(REFUSED), "{error}");
    let recorded = starts(&fixture.runtime, THREAD);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].intake_generation.as_deref(), Some("github:3"));
    assert_eq!(recorded[0].kind(), StartKind::GithubIntake);
    assert!(fixture.runtime.failed_intake_start(run));
    let receipts = fixture
        .runtime
        .host_input_receipts(&[PROMPT.to_string()])
        .unwrap();
    assert_eq!(
        receipts[0].reason.as_deref(),
        Some(storage::INTAKE_UNVERIFIED)
    );
}

// Given: a Discord intake
// When: its first input is accepted
// Then: its start record keeps the persisted text it always had
#[tokio::test]
async fn discord_start_record_text_unchanged() {
    let fixture = Fixture::new();
    fixture
        .runtime
        .declare_discord_intake(Arc::new(crate::discord_intake::tests::Authority(
            AtomicBool::new(true),
        )));
    let thread = crate::discord_intake::tests::THREAD;
    fixture
        .runtime
        .delegate_chat(
            thread,
            Role::Orchestrator,
            "hi".into(),
            crate::discord_intake::tests::intake_config(),
        )
        .unwrap();
    let recorded = starts(&fixture.runtime, thread);
    assert_eq!(
        recorded[0].intake_generation.as_deref(),
        Some("i0000000000000007-1")
    );
    assert_eq!(recorded[0].kind(), StartKind::DiscordIntake);
}

// Given: a stopped GitHub intake
// When: a new runtime restores it explicitly and takes a further input
// Then: it keeps the intake category and purpose, sends the same tools after the messages it
//       had already sent, and saves the marker again
#[tokio::test]
async fn cold_restore_keeps_intake_category_and_marker() {
    let (fixture, run, first) = stopped_intake().await;
    let (model, mut sent) = recorder();
    let runtime = restarted(&fixture, model);
    declare(&runtime, true);
    runtime.resume_chat(run, github_config()).unwrap();
    wait_for_waiting(&runtime, run).await;
    let config = runtime.entry(run).unwrap().config.clone();
    assert_eq!(config.category.as_deref(), Some("intake"));
    assert_eq!(config.purpose, github_config().purpose);

    runtime
        .continue_goal(run, "more".into(), github_config())
        .unwrap();
    let next = sent.recv().await.unwrap();
    assert_eq!(next.run, run.to_string());
    assert_eq!(next.tools, first.tools);
    assert_eq!(next.messages[..first.messages.len()], first.messages[..]);
    wait_for_waiting(&runtime, run).await;
    let descriptor = descriptor_of(&saved_record(&runtime, run));
    assert_eq!(descriptor.github_intake, Some(generation()));
    assert_eq!(descriptor.category.as_deref(), Some("intake"));
    assert_eq!(
        descriptor.non_restorable_reason.as_deref(),
        Some(crate::github_intake::RENEWAL_REQUIRED)
    );
}

// Given: a saved GitHub intake
// When: its saved catalog lacks one of the three tools or holds another one
// Then: it is not restored
#[tokio::test]
async fn restore_refused_with_missing_or_extra_tool() {
    let (fixture, run, _) = stopped_intake().await;
    let (model, _sent) = recorder();
    let runtime = restarted(&fixture, model);
    declare(&runtime, true);
    let record = saved_record(&runtime, run);
    let saved = descriptor_of(&record);
    let check = |descriptor: &RunRestoreDescriptor| {
        runtime.validate_history_restore(&record, descriptor, &github_config())
    };
    check(&saved).unwrap();
    let mut missing = saved.clone();
    missing.tool_names.pop();
    assert_eq!(refusal(check(&missing)), REFUSED);
    let mut extra = saved;
    extra.tool_names.push("shell".into());
    assert_eq!(refusal(check(&extra)), REFUSED);
}

// Given: a saved GitHub intake
// When: the presented configuration, the saved record or the renewed authority differs
// Then: it is not restored
#[tokio::test]
async fn restore_requires_matching_marker_and_renewal() {
    let (fixture, run, _) = stopped_intake().await;
    let (model, _sent) = recorder();
    let runtime = restarted(&fixture, model);
    let record = saved_record(&runtime, run);
    let saved = descriptor_of(&record);
    // No authority declared yet.
    assert_eq!(
        refusal(runtime.validate_history_restore(&record, &saved, &github_config())),
        REFUSED
    );
    let authority = declare(&runtime, false);
    assert_eq!(
        refusal(runtime.validate_history_restore(&record, &saved, &github_config())),
        REFUSED
    );
    authority.0.store(true, Ordering::SeqCst);
    runtime
        .validate_history_restore(&record, &saved, &github_config())
        .unwrap();

    let presented = [
        RunConfig::default(),
        RunConfig {
            purpose: RunPurpose::GithubIntake {
                generation: GithubGeneration::from_u64(4),
            },
            ..github_config()
        },
        RunConfig {
            project_root: Some("/work/other".into()),
            ..github_config()
        },
        RunConfig {
            category: None,
            ..github_config()
        },
    ];
    for config in presented {
        assert_eq!(
            refusal(runtime.validate_history_restore(&record, &saved, &config)),
            REFUSED,
            "{config:?}"
        );
    }
    let changes: [fn(&mut RunRestoreDescriptor); 3] = [
        |saved| saved.restorable = true,
        |saved| saved.non_restorable_reason = None,
        |saved| saved.thread_id = Some("thread-other".into()),
    ];
    for change in changes {
        let mut changed = saved.clone();
        change(&mut changed);
        assert_eq!(
            refusal(runtime.validate_history_restore(&record, &changed, &github_config())),
            REFUSED
        );
    }
}

// Given: a saved GitHub intake
// When: it is used as a fork seed, or handed off to a lane
// Then: both are refused
#[tokio::test]
async fn fork_and_escalation_refused_for_github_intake() {
    let (fixture, run, _) = stopped_intake().await;
    let forked = fixture.runtime.delegate_chat_seeded(
        "fork",
        Role::Orchestrator,
        "branch".into(),
        RunConfig::default(),
        Some(crate::restore::ChatForkSeed {
            source_run_id: run.to_string(),
            context_len: 1,
        }),
    );
    assert_eq!(refusal(forked.map(|_| ())), REFUSED);

    let memo = crate::EscalationMemo {
        source_run_id: run,
        original_request: "request".into(),
        escalation_reason: "coordinate".into(),
        findings: vec![],
        files_touched: vec![],
        blockers: vec![],
        workspace_state: String::new(),
        suggested_next: String::new(),
    };
    let publication = crate::runtime::cancellation::ExecutionControl::new(false).publication();
    assert_eq!(
        fixture.runtime.prepare_handoff_to_lane(
            &memo,
            &github_config(),
            Default::default(),
            &publication
        ),
        Err(REFUSED.to_owned())
    );
}

// Given: a saved GitHub intake whose record also carries a Discord marker, beside a saved
//        ordinary conversation
// When: each is restored
// Then: the mixed record alone is refused, with the reason in the error and in the restore
//       diagnostic
#[tokio::test]
async fn mixed_marker_refusal_is_observable_and_local() {
    let (fixture, run, _) = stopped_intake().await;
    let ordinary = fixture.terminal().await;
    let mut record = saved_record(&fixture.runtime, run);
    let mut config: serde_json::Value = serde_json::from_str(&record.config_json).unwrap();
    config["discord_intake"] = serde_json::json!("i0000000000000007-1");
    record.config_json = config.to_string();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    let (model, _sent) = recorder();
    let runtime = restarted(&fixture, model);
    declare(&runtime, true);
    let mut events = runtime.shared.bus.subscribe();

    let refused = runtime.resume_chat(run, github_config());
    assert_eq!(refusal(refused.map(|_| ())), REFUSED);
    let diagnostic = loop {
        if let event_bus::EventKind::Diagnostic(event) = events.recv().await.unwrap().kind
            && event.code == event_bus::event::diagnostic_codes::CHAT_RESUME_FAILED
        {
            break event;
        }
    };
    assert_eq!(diagnostic.run_id, Some(run.to_string()));
    assert!(diagnostic.detail.contains(REFUSED), "{}", diagnostic.detail);
    runtime.resume_chat(ordinary, RunConfig::default()).unwrap();
}

// Given: saved roots of an ordinary conversation, of each intake, and one that cannot be read
// When: each is judged for learning at a boundary
// Then: only the ordinary one may be learned from
#[tokio::test]
async fn learning_judgement_completes_for_saved_ordinary_discord_github_and_unreadable() {
    let (fixture, run, _) = stopped_intake().await;
    let (model, _sent) = recorder();
    let runtime = restarted(&fixture, model);
    let record = saved_record(&runtime, run);
    let marked = |id: u64, markers: serde_json::Value| {
        let mut config: serde_json::Value = serde_json::from_str(&record.config_json).unwrap();
        let fields = config.as_object_mut().unwrap();
        fields.remove("github_intake");
        fields.extend(markers.as_object().unwrap().clone());
        let mut record = record.clone();
        record.run_id = RunId::new(id).to_string();
        record.config_json = config.to_string();
        fixture
            .storage
            .handle()
            .upsert_run_context(&record)
            .unwrap();
        RunId::new(id)
    };
    let ordinary = marked(901, serde_json::json!({}));
    let discord = marked(
        902,
        serde_json::json!({"discord_intake": "i0000000000000007-1"}),
    );
    let github = marked(903, serde_json::json!({"github_intake": 3}));
    let unreadable = marked(
        904,
        serde_json::json!({"github_intake": "not a generation"}),
    );

    assert!(runtime.boundary_root_eligible(ordinary));
    assert!(!runtime.boundary_root_eligible(discord));
    assert!(!runtime.boundary_root_eligible(github));
    assert!(!runtime.boundary_root_eligible(unreadable));
    assert_eq!(runtime.saved_intake_marker_kind(ordinary), Ok(None));
    assert_eq!(
        runtime.saved_intake_marker_kind(discord),
        Ok(Some(crate::IntakeKind::Discord))
    );
    assert_eq!(
        runtime.saved_intake_marker_kind(github),
        Ok(Some(crate::IntakeKind::Github))
    );
    assert_eq!(runtime.saved_intake_marker_kind(unreadable), Err(()));
    assert!(!runtime.is_saved_discord_intake(&github.to_string()));
    assert!(runtime.is_saved_discord_intake(&discord.to_string()));
}

// Given: a live GitHub intake and a live ordinary conversation
// When: each is judged for learning at a boundary
// Then: only the ordinary one may be learned from
#[tokio::test]
async fn learning_refused_live_github_intake() {
    let (model, _sent) = recorder();
    let fixture = fixture_with(model);
    let runtime = &fixture.runtime;
    declare(runtime, true);
    let intake = start(runtime);
    let ordinary = runtime
        .delegate_chat(
            CHAT,
            Role::Orchestrator,
            "hi".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!runtime.boundary_root_eligible(intake));
    assert!(runtime.boundary_root_eligible(ordinary));
}

// Given: a saved GitHub intake history and a saved ordinary one with no verified sidecar
// When: each history is read for display, then again with the sidecar row removed
// Then: the intake's is refused both times, the ordinary one is readable
#[tokio::test]
async fn saved_github_intake_history_requires_sidecar() {
    let fixture = Fixture::new();
    let store = fixture.runtime.shared.run_store.get().unwrap();
    for (id, config, unverified, missing) in [
        (
            905,
            r#"{"github_intake":3}"#,
            Err("provenance unverified".into()),
            Err("provenance missing".into()),
        ),
        (906, "{}", Ok(Default::default()), Ok(Default::default())),
    ] {
        let record = storage::RunContextRecord {
            run_id: RunId::new(id).to_string(),
            role: Role::Orchestrator.name().into(),
            name: "root".into(),
            parent_run_id: None,
            config_json: config.into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Stopped".into(),
            restorable: false,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        };
        fixture
            .storage
            .handle()
            .upsert_run_context(&record)
            .unwrap();
        assert_eq!(
            store.discord_notice_messages(&record.run_id, "[]"),
            unverified
        );
        rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3"))
            .unwrap()
            .execute(
                "DELETE FROM run_context_provenance WHERE run_id = ?1",
                [&record.run_id],
            )
            .unwrap();
        assert_eq!(store.discord_notice_messages(&record.run_id, "[]"), missing);
    }
}

// Given: the saved histories of a GitHub intake and of an ordinary root
// When: each is judged as the lead of a Discord candidate
// Then: only the ordinary history is verified
#[tokio::test]
async fn saved_github_intake_never_verified_as_discord_lead() {
    let (fixture, run, _) = stopped_intake().await;
    let ordinary = fixture.runtime.delegate_background(
        Role::Orchestrator,
        "work".into(),
        RunConfig::default(),
    );
    fixture.runtime.wait(ordinary).await.unwrap();
    assert!(fixture.runtime.lead_history_verified(ordinary, false));
    assert!(!fixture.runtime.lead_history_verified(run, false));
}

// Given: a saved ordinary root
// When: its descriptor is read back
// Then: it carries no GitHub intake key: the record is written as before
#[tokio::test]
async fn ordinary_descriptor_json_unchanged() {
    let fixture = Fixture::new();
    let run = fixture.terminal().await;
    let record = saved_record(&fixture.runtime, run);
    assert!(!record.config_json.contains("github_intake"));
}

fn mark_catalog() -> crate::SystemPromptCatalog {
    let mut builder = crate::SystemPromptCatalog::builder();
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
        .category_overlay("intake", "INTAKE-OVERLAY")
        .build()
        .unwrap()
}

// Given: a project with rules, an allowed directory, a thread scratch and a sandbox root
// When: an ordinary root and a GitHub intake root are started in it
// Then: the ordinary one is told all of them; the intake gets its overlay and none of them,
//       nor the lane sentence
#[tokio::test]
async fn github_intake_system_has_overlay_without_skills_rules_dirs_scratch_workspace() {
    let project = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let extra = extra.path().canonicalize().unwrap();
    let scratch = scratch.path().canonicalize().unwrap().join("scratch");
    std::fs::write(root.join("AGENTS.md"), "RULES-MARK\n").unwrap();

    let (model, mut sent) = recorder();
    let fixture = fixture_with(model);
    let runtime = fixture
        .runtime
        .clone()
        .with_system_prompts(Arc::new(mark_catalog()))
        .with_project_rules(Arc::new(crate::RulesSource::new(
            crate::ProjectTrust::Approved,
            crate::RulesSettings::from(&config::RulesConfig::default()),
            None,
            Some(root.clone()),
            None,
        )))
        .with_sandbox_root(root.clone());
    runtime.set_project_allowed_directories(root.clone(), vec![extra.clone()]);
    runtime.set_thread_scratch(Arc::new(crate::scratch::ThreadScratch::at(scratch.clone())));
    declare(&runtime, true);

    runtime
        .delegate_chat(
            CHAT,
            Role::Orchestrator,
            "hi".into(),
            RunConfig {
                project_root: Some(root.clone()),
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let ordinary = sent.recv().await.unwrap().text(None);
    let intake = start_with(
        &runtime,
        PROMPT,
        RunConfig {
            project_root: Some(root.clone()),
            ..github_config()
        },
    );
    let request = sent.recv().await.unwrap();
    assert_eq!(request.run, intake.to_string());
    let everything = request.text(None);
    for marker in [
        "RULES-MARK",
        extra.to_str().unwrap(),
        scratch.to_str().unwrap(),
        root.to_str().unwrap(),
        "A lane keeps running",
    ] {
        assert!(ordinary.contains(marker), "ordinary lacks {marker}");
        assert!(!everything.contains(marker), "intake has {marker}");
    }
    let system = request.text(Some(providers::Role::System));
    assert!(system.contains("Orchestrator-BASELINE"), "{system}");
    assert!(system.contains("INTAKE-OVERLAY"), "{system}");
}
