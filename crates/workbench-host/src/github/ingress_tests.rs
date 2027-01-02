//! Threads reserved for a GitHub intake, through the real command host: what each ingress
//! refuses before it writes anything, and what stays as it was. The configuration directory
//! holds `config.toml` and the sidebar, as a core's does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use event_bus::{AgentRunPhase, EventBus, EventKind, EventReceiver, LifecycleEvent};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::github_intake::{
    GITHUB_INTAKE_TOOLS, GithubClaim, GithubIntakeAuthority, INTAKE_CATEGORY,
};
use runtime::{
    AgentInvocationContext, AgentModel, AgentRuntime, IntakeKind, Role, RunConfig, RunId,
    RunPurpose, RunStore, RuntimeError,
};
use workbench_protocol::commands::{
    Command, CommandDisposition, CommandReply, ComposerRole as WireRole, ContinueChat, SendChat,
    SubmitGoal,
};
use workbench_protocol::envelope::{Provenance, Surface};
use workbench_protocol::errors::{ErrorCode, WorkbenchError};
use workbench_protocol::ids::{ClientId, InvocationId, ProjectId, SubmissionId, ThreadId};
use workbench_protocol::namespaces::execution::invocation::{InvocationRole, StartInvocation};
use workbench_protocol::namespaces::{ConversationCommand, ExecutionCommand};
use workspace_state::SidebarStore;

use super::designation::{self, REFUSAL};
use super::host::{self, GithubHost};
use crate::areas::Areas;
use crate::areas::workspace::WorkspaceArea;
use crate::attachments::{AttachmentService, ChatAttachment};
use crate::commands::{
    ChatInput, CommandService, ComposerRole, ContinueInput, GoalInput, HostCommand, HostEvent,
    RejectKind, StopExpectation,
};
use crate::ingress::CommandHost;
use crate::projects::StaticProjects;

pub(super) const T: &str = "thread-github";
pub(super) const PROJECT: &str = "p1";

/// Answers at once and counts the requests.
struct Model(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl AgentModel for Model {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "reply".into(),
                }],
            },
            usage: Default::default(),
            finish_reason: FinishReason::Stop,
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "designation-test".into()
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

pub(super) struct Harness {
    pub(super) dir: tempfile::TempDir,
    pub(super) storage: storage::Storage,
    pub(super) runtime: AgentRuntime,
    pub(super) host: CommandHost,
    pub(super) requests: Arc<AtomicUsize>,
    pub(super) events: EventReceiver,
}

impl Harness {
    /// A core whose configuration directory holds no `config.toml`.
    pub(super) fn new() -> Self {
        let requests = Arc::new(AtomicUsize::new(0));
        let model = Arc::new(Model(requests.clone()));
        Self::with(Arc::new(Stub("github_read")), model, requests)
    }

    /// [`Self::new`] with `read` as its `github_read` and `model` answering.
    pub(super) fn with(
        read: Arc<dyn tools::Tool>,
        model: Arc<dyn AgentModel>,
        requests: Arc<AtomicUsize>,
    ) -> Self {
        Self::with_tools(vec![read], model, requests)
    }

    /// [`Self::with`] over several real tools, each in place of the stub of its name.
    pub(super) fn with_tools(
        real: Vec<Arc<dyn tools::Tool>>,
        model: Arc<dyn AgentModel>,
        requests: Arc<AtomicUsize>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        let storage_config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(storage_config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(4096));
        let events = bus.subscribe();
        let mut executor = tools::ToolExecutor::new(bus.clone());
        for name in GITHUB_INTAKE_TOOLS
            .into_iter()
            .chain(runtime::discord_intake::INTAKE_TOOLS)
        {
            let _ = executor.register(Arc::new(Stub(name)));
        }
        // Replaces the stub of the same name.
        for tool in real {
            executor.register(tool).unwrap();
        }
        let runtime = AgentRuntime::new(bus, Arc::new(executor), model)
            .with_run_store(RunStore::open(&storage_config, storage.handle()).unwrap());
        let sidebar = dir.path().join("config/sidebar.json");
        let service = CommandService::new(runtime.clone(), tokio::runtime::Handle::current())
            .with_sidebar_path(sidebar.clone())
            .with_reminder_writer(storage.handle());
        let mut projects = StaticProjects::default();
        projects.insert(
            &ProjectId::new(PROJECT).unwrap(),
            dir.path().join("project").canonicalize().unwrap(),
        );
        let areas = Areas {
            workspace: WorkspaceArea::with_store(
                SidebarStore::new(&sidebar),
                Some(runtime.clone()),
                Vec::new(),
                None,
                |_| false,
            ),
            ..Default::default()
        };
        let host = CommandHost::new(service)
            .with_projects(projects)
            .with_lane_sidebar_path(sidebar, crate::archive_grace::ArchiveGrace::immediate())
            .with_areas(areas);
        Self {
            dir,
            storage,
            runtime,
            host,
            requests,
            events,
        }
    }

    pub(super) fn config_dir(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    pub(super) fn project(&self) -> PathBuf {
        self.dir.path().join("project").canonicalize().unwrap()
    }

    pub(super) fn main_file(&self) -> PathBuf {
        self.config_dir().join("config.toml")
    }

    pub(super) fn write_config(&self, text: &str) {
        std::fs::write(self.main_file(), text).unwrap();
    }

    /// Names `thread` as a GitHub intake in the main file.
    pub(super) fn reserve(&self, thread: &str) {
        self.write_config(&github(thread));
    }

    pub(super) fn sidebar(&self) -> Option<Vec<u8>> {
        std::fs::read(self.config_dir().join("sidebar.json")).ok()
    }

    pub(super) fn database(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("host.db")).unwrap()
    }

    pub(super) fn rows(&self, table: &str) -> i64 {
        self.database()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    /// Everything an accepted input would have left.
    pub(super) fn written(&self) -> (Option<Vec<u8>>, [i64; 3], usize, usize) {
        (
            self.sidebar(),
            [
                "host_chat_submissions",
                "host_input_receipts",
                "thread_root_starts",
            ]
            .map(|table| self.rows(table)),
            self.runtime.list_agents().len(),
            self.requests.load(Ordering::SeqCst),
        )
    }

    pub(super) fn chat(&self, thread: &str, submission: &str) -> SendChat {
        SendChat {
            project: ProjectId::new(PROJECT).unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            submission_id: SubmissionId::new(submission).unwrap(),
            composer_role: WireRole::Orchestrator,
            text: format!("message {submission}"),
            skills: Vec::new(),
            attachments: Vec::new(),
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        }
    }

    pub(super) fn command(
        &mut self,
        command: ConversationCommand,
    ) -> Result<CommandReply, WorkbenchError> {
        self.host
            .handle_command(Command::Conversation(command), human())
    }

    pub(super) fn send(&mut self, send: SendChat) -> Result<CommandReply, WorkbenchError> {
        self.command(ConversationCommand::SendChat(send))
    }

    pub(super) fn send_text(
        &mut self,
        thread: &str,
        submission: &str,
    ) -> Result<CommandReply, WorkbenchError> {
        let send = self.chat(thread, submission);
        self.send(send)
    }

    pub(super) fn create_goal(&mut self, thread: &str) -> Result<CommandReply, WorkbenchError> {
        self.command(ConversationCommand::CreateGoal(SubmitGoal {
            project: ProjectId::new(PROJECT).unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            objective: "ship it".into(),
            references: Vec::new(),
            constraints: Vec::new(),
            delegation: None,
            thread_review: None,
        }))
    }

    pub(super) fn continue_chat(&mut self, thread: &str) -> Result<CommandReply, WorkbenchError> {
        self.command(ConversationCommand::ContinueChat(ContinueChat {
            project: ProjectId::new(PROJECT).unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            composer_role: WireRole::Orchestrator,
            model_preference: None,
        }))
    }

    pub(super) fn local(&mut self, command: HostCommand) -> Vec<HostEvent> {
        self.host.submit_local(command, &human())
    }

    pub(super) fn input(&self, thread: &str, submission: &str) -> ChatInput {
        ChatInput {
            submission_id: submission.into(),
            project_root: Some(self.project()),
            composer_role: ComposerRole::Orchestrator,
            attachments: Vec::new(),
            thread_id: thread.into(),
            text: format!("message {submission}"),
            skills: Vec::new(),
            model_preference: runtime::ModelPreferenceUpdate::Keep,
            fork_seed: None,
            thread_review: None,
        }
    }

    /// Waits until `run` has ended its turn.
    pub(super) async fn waiting(&mut self, run: RunId) {
        loop {
            if matches!(
                self.events.recv().await.unwrap().kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Waiting,
                    ..
                }) if run_id == run.to_string()
            ) {
                return;
            }
        }
    }

    /// An ordinary conversation on `thread` whose first turn ended and that was then stopped.
    pub(super) async fn finished_root(&mut self, thread: &str) -> RunId {
        let run = run_of(&self.send_text(thread, "first").unwrap());
        self.waiting(run).await;
        self.host
            .service_mut()
            .submit_authorized(HostCommand::StopChat {
                thread_id: thread.into(),
                expected_root: run.to_string(),
                expected: StopExpectation::RootOnly,
            });
        self.runtime.wait(run).await.unwrap();
        run
    }

    pub(super) fn upload(&self, thread: &str) -> workbench_protocol::ids::AttachmentId {
        AttachmentService::new(self.runtime.attachment_root().unwrap())
            .upload_bytes(
                ProjectId::new(PROJECT).unwrap(),
                ThreadId::new(thread).unwrap(),
                "draft".into(),
                "note.txt".into(),
                "text/plain".into(),
                b"attached",
            )
            .unwrap()
            .id
    }

    pub(super) fn attachment_files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        collect(self.runtime.attachment_root().unwrap().path(), &mut files);
        files
    }

    pub(super) fn designated(&self, thread: &str) -> bool {
        designation::is_designated(&self.config_dir(), &self.runtime, thread)
    }

    /// Forgets what the process saw and reads the file as a starting core does.
    pub(super) fn restart(&self) {
        designation::forget_for_test(&self.config_dir());
        designation::seed(&self.config_dir());
    }
}

fn collect(path: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, files);
        } else {
            files.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
}

fn github(thread: &str) -> String {
    format!(
        "version = 3\n[github.bindings.app]\nproject_root = \"/work/app\"\nintake_thread = \"{thread}\"\nrepos = [\"octo/app\"]\n"
    )
}

pub(super) fn discord(thread: &str, root: &Path, enabled: bool) -> String {
    format!(
        "[discord.bindings.main]\nenabled = {enabled}\nproject_root = \"{}\"\nbot_user_id = \"300\"\nintake_thread = \"{thread}\"\ncredential = {{ type = \"keyring\", service = \"evorch\", account = \"discord\" }}\n[discord.bindings.main.guilds.100.channels.200]\ncontent_disclosure_confirmed = true\n",
        root.display()
    )
}

pub(super) fn human() -> Provenance {
    Provenance::human(Surface::Desktop, ClientId::new("operator").unwrap())
}

pub(super) fn run_of(reply: &CommandReply) -> RunId {
    reply.run_id.as_ref().unwrap().as_str().parse().unwrap()
}

pub(super) fn assert_reserved(result: Result<CommandReply, WorkbenchError>) {
    let error = result.expect_err("a reserved thread takes no input");
    assert_eq!(error.code, ErrorCode::PermissionDenied, "{error:?}");
    assert_eq!(error.message, REFUSAL);
}

pub(super) fn assert_refused_events(events: &[HostEvent]) {
    match events {
        [HostEvent::ChatRejected { kind, reason, .. }] => {
            assert_eq!(*kind, RejectKind::Fenced);
            assert_eq!(reason, REFUSAL);
        }
        other => panic!("a single refusal was expected: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn wire_send_to_new_designated_thread_refused_without_side_effects() {
    let mut core = Harness::new();
    core.reserve(T);
    let before = core.written();
    assert_reserved(core.send_text(T, "s1"));
    let create = core.chat(T, "s2");
    assert_reserved(core.command(ConversationCommand::CreateExecution(create)));
    let registration = core.chat(T, "s3");
    assert_reserved(
        core.host
            .reserve_new_chat_thread(&registration)
            .map(|()| CommandReply::accepted()),
    );
    assert_eq!(core.written(), before);
    assert!(core.runtime.thread_goal(T).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn wire_send_with_model_choice_to_designated_thread_keeps_stored_choice() {
    let mut core = Harness::new();
    let listed = core.chat(T, "list");
    core.host.reserve_new_chat_thread(&listed).unwrap();
    core.reserve(T);
    let before = core.written();
    let mut chosen = core.chat(T, "s1");
    chosen.model_preference = Some(workbench_protocol::commands::ModelPreference {
        profile: "local".into(),
        model: Some("chosen".into()),
        speed: Default::default(),
        daybreak: Default::default(),
        reasoning_effort: None,
    });
    assert_reserved(core.send(chosen));
    assert_eq!(core.written(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn wire_send_with_attachment_to_designated_thread_leaves_upload_uncommitted() {
    let mut core = Harness::new();
    let listed = core.chat(T, "list");
    core.host.reserve_new_chat_thread(&listed).unwrap();
    let id = core.upload(T);
    core.reserve(T);
    let before = (core.written(), core.attachment_files());
    let mut send = core.chat(T, "s1");
    send.attachments = vec![id];
    assert_reserved(core.send(send.clone()));
    assert_eq!((core.written(), core.attachment_files()), before);

    core.write_config("version = 3\n");
    core.send(send).unwrap();
    assert_ne!(
        core.attachment_files(),
        before.1,
        "an accepted send commits"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn local_send_refused_before_attachment_commit() {
    let mut core = Harness::new();
    let listed = core.chat(T, "list");
    core.host.reserve_new_chat_thread(&listed).unwrap();
    let id = core.upload(T);
    let reference = AttachmentService::new(core.runtime.attachment_root().unwrap())
        .references(
            &ProjectId::new(PROJECT).unwrap(),
            &ThreadId::new(T).unwrap(),
            &[id],
        )
        .unwrap();
    core.reserve(T);
    let before = (core.written(), core.attachment_files());
    let mut input = core.input(T, "s1");
    input.attachments = reference
        .into_iter()
        .map(ChatAttachment::Uploaded)
        .collect();
    assert_refused_events(&core.local(HostCommand::SendChat(input)));
    assert_eq!((core.written(), core.attachment_files()), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn create_goal_on_designated_thread_refused_without_reservation() {
    let mut core = Harness::new();
    core.reserve(T);
    let before = core.written();
    assert_reserved(core.create_goal(T));
    assert_eq!(core.written(), before);
    assert!(core.runtime.thread_goal(T).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_continue_on_designated_thread_refused() {
    let mut core = Harness::new();
    core.finished_root(T).await;
    core.reserve(T);
    let before = core.written();
    assert_reserved(core.continue_chat(T));
    assert_eq!(core.written(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_resume_on_designated_thread_refused() {
    let mut core = Harness::new();
    core.finished_root(T).await;
    core.reserve(T);
    let before = core.written();
    assert_refused_events(&core.local(HostCommand::ContinueChat(ContinueInput {
        project_root: Some(core.project()),
        thread_id: T.into(),
        composer_role: ComposerRole::Orchestrator,
        automatic: true,
    })));
    assert_eq!(core.written(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_send_after_designation_still_answers_original_run() {
    let mut core = Harness::new();
    let accepted = core.send_text(T, "s1").unwrap();
    let run = run_of(&accepted);
    core.waiting(run).await;
    let local = core.input(T, "l1");
    let first = core.local(HostCommand::SendChat(local.clone()));
    assert!(
        matches!(first.as_slice(), [HostEvent::ChatAccepted { .. }]),
        "{first:?}"
    );
    core.waiting(run).await;
    core.reserve(T);
    let before = core.written();
    let again = core.send_text(T, "s1").unwrap();
    assert_eq!(again.disposition, CommandDisposition::AlreadyApplied);
    assert_eq!(again.run_id, accepted.run_id);
    assert_eq!(
        format!("{:?}", core.local(HostCommand::SendChat(local))),
        format!("{first:?}"),
        "a local resend keeps its duplicate reply"
    );
    assert_reserved(core.send_text(T, "s2"));
    assert_eq!(core.written(), before);
}

/// The reply, without what differs between two cores.
fn outcome(result: Result<CommandReply, WorkbenchError>) -> Result<bool, (ErrorCode, String)> {
    result
        .map(|reply| reply.run_id.is_some())
        .map_err(|error| (error.code, error.message))
}

struct NeverConnects;

#[async_trait::async_trait]
impl crate::discord::host::Connector for NeverConnects {
    async fn connect(
        &self,
        _: &config::DiscordBinding,
    ) -> Result<crate::discord::host::Connected, crate::discord::host::ConnectFailure> {
        Err(crate::discord::host::ConnectFailure::Transport)
    }

    async fn credential(
        &self,
        _: &config::DiscordBinding,
    ) -> Result<crate::discord::host::CredentialDigest, crate::discord::host::ConnectFailure> {
        Err(crate::discord::host::ConnectFailure::Transport)
    }
}

/// A core whose Discord host holds a current intake on `T`, with or without `[github]` naming
/// the same thread. The Discord host is returned to keep it alive.
fn discord_intake_core(also_github: bool) -> (Harness, Arc<crate::discord::host::DiscordHost>) {
    let core = Harness::new();
    let github = if also_github {
        github(T)
    } else {
        "version = 3\n".into()
    };
    core.write_config(&format!("{github}{}", discord(T, &core.project(), true)));
    let sidebar = SidebarStore::new(core.config_dir().join("sidebar.json"));
    let mut document = workspace_state::SidebarDocument::default();
    document
        .sidebar
        .add_project(
            workspace_state::ProjectId::new(PROJECT),
            "project",
            &core.project(),
        )
        .unwrap();
    document
        .sidebar
        .threads
        .push(workspace_state::ThreadRecord::new(
            workspace_state::ThreadId::new(T),
            workspace_state::ProjectId::new(PROJECT),
            "Discord",
        ));
    sidebar.write(&sidebar.lock().unwrap(), &document).unwrap();
    core.storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: T.into(),
            project_id: Some(PROJECT.into()),
            project_root: Some(core.project().to_string_lossy().into_owned()),
            chat_role: Some("Orchestrator".into()),
            created_at_ns: 1,
            updated_at_ns: 1,
            ..Default::default()
        }])
        .unwrap();
    let host = crate::discord::install(
        &core.runtime,
        &core.config_dir(),
        core.storage.handle(),
        Arc::new(NeverConnects),
    )
    .expect("a Discord host");
    assert!(crate::discord::host::intake_config(&core.config_dir(), T).is_some());
    (core, host)
}

#[tokio::test(flavor = "multi_thread")]
async fn current_discord_intake_takes_priority_at_every_gate() {
    let mut outcomes = Vec::new();
    for also_github in [false, true] {
        let (mut wire, _wire_host) = discord_intake_core(also_github);
        let sent = outcome(wire.send_text(T, "s1"));
        let (mut goal, _goal_host) = discord_intake_core(also_github);
        let created = outcome(goal.create_goal(T));
        let (mut local, _local_host) = discord_intake_core(also_github);
        let input = local.input(T, "s1");
        let locally = local
            .local(HostCommand::SendChat(input))
            .iter()
            .map(std::mem::discriminant)
            .collect::<Vec<_>>();
        assert_eq!(wire.designated(T), also_github);
        outcomes.push((sent, created, locally));
    }
    assert_eq!(outcomes[0], outcomes[1]);
    assert_eq!(outcomes[0].0, Ok(true), "the intake accepts the send");
}

#[tokio::test(flavor = "multi_thread")]
async fn final_gate_refuses_service_level_send_and_goal() {
    let mut core = Harness::new();
    core.reserve(T);
    let before = core.written();
    let input = core.input(T, "s1");
    let project_root = core.project();
    let service = core.host.service_mut();
    assert_refused_events(&service.submit_authorized(HostCommand::SendChat(input)));
    service
        .bindings
        .goal_projects
        .insert(T.into(), "earlier".into());
    assert_refused_events(
        &service.submit_authorized(HostCommand::SubmitGoal(GoalInput {
            project_root: Some(project_root),
            project_id: PROJECT.into(),
            thread_id: T.into(),
            goal: "ship it".into(),
            references: Vec::new(),
            constraints: Vec::new(),
        })),
    );
    assert_eq!(service.bindings.goal_projects[T], "earlier");
    assert_eq!(core.written(), before);
    assert!(core.runtime.thread_goal(T).is_none());
}

/// The events of one send, without the run id.
async fn ordinary_send(config: Option<&str>) -> Vec<String> {
    let mut core = Harness::new();
    if let Some(config) = config {
        core.write_config(config);
    }
    let input = core.input("ordinary", "s1");
    let events = core.local(HostCommand::SendChat(input));
    let [HostEvent::ChatAccepted { run_id, thread_id }] = events.as_slice() else {
        panic!("accepted: {events:?}")
    };
    core.waiting(run_id.parse().unwrap()).await;
    vec![
        thread_id.clone(),
        core.rows("thread_root_starts").to_string(),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn undesignated_thread_events_unchanged() {
    assert_eq!(
        ordinary_send(Some(&github(T))).await,
        ordinary_send(None).await
    );
}

struct CurrentGithub;

impl GithubIntakeAuthority for CurrentGithub {
    fn is_current(&self, claim: GithubClaim<'_>) -> bool {
        claim.thread == T && claim.generation == config::GithubGeneration::from_u64(3)
    }
}

/// The configuration of a current GitHub intake, which only a test can hold.
fn github_intake(project: PathBuf) -> RunConfig {
    RunConfig {
        project_root: Some(project),
        purpose: RunPurpose::GithubIntake {
            generation: config::GithubGeneration::from_u64(3),
        },
        category: Some(INTAKE_CATEGORY.into()),
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

/// Makes `resolve` answer the service's intake question, and counts the questions.
fn resolve_intake(
    core: &mut Harness,
    resolve: impl Fn(usize) -> bool + Send + Sync + 'static,
) -> Arc<Mutex<usize>> {
    core.runtime.declare_github_intake(Arc::new(CurrentGithub));
    let calls = Arc::new(Mutex::new(0));
    let counted = calls.clone();
    let authority = github_intake(core.project());
    core.host
        .service_mut()
        .set_intake_config_for_test(Arc::new(move |_| {
            let mut calls = counted.lock().unwrap();
            *calls += 1;
            resolve(*calls).then(|| (IntakeKind::Github, authority.clone()))
        }));
    calls
}

#[tokio::test(flavor = "multi_thread")]
async fn g5_reuses_the_single_resolved_intake() {
    // None first: a later answer must not release the refusal.
    let mut core = Harness::new();
    core.reserve(T);
    let calls = resolve_intake(&mut core, |call| call > 1);
    let before = core.written();
    let input = core.input(T, "s1");
    assert_refused_events(
        &core
            .host
            .service_mut()
            .submit_authorized(HostCommand::SendChat(input)),
    );
    assert_eq!(*calls.lock().unwrap(), 1);
    assert_eq!(core.written(), before);

    let mut core = Harness::new();
    core.reserve(T);
    let calls = resolve_intake(&mut core, |call| call == 1);
    let input = core.input(T, "s1");
    let events = core
        .host
        .service_mut()
        .submit_authorized(HostCommand::SendChat(input));
    let [HostEvent::ChatAccepted { run_id, .. }] = events.as_slice() else {
        panic!("accepted: {events:?}")
    };
    core.waiting(run_id.parse().unwrap()).await;
    assert_eq!(*calls.lock().unwrap(), 1);
    let saved = core
        .runtime
        .with_storage_reader(|db| db.run_context(run_id))
        .unwrap()
        .unwrap()
        .unwrap();
    let saved: serde_json::Value = serde_json::from_str(&saved.config_json).unwrap();
    assert_eq!(saved["github_intake"], 3);
    assert_eq!(saved["category"], INTAKE_CATEGORY);
    assert_eq!(
        saved["project_root"],
        serde_json::to_value(core.project()).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_binding_thread_still_designated() {
    let mut core = Harness::new();
    core.write_config(&format!("{}surprise = 1\n", github(T)));
    assert_reserved(core.send_text(T, "s1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn github_start_record_designates_without_config() {
    let mut core = Harness::new();
    core.database()
        .execute(
            "INSERT INTO thread_root_starts(run_id, thread_id, intake_generation, created_at_ns) VALUES ('run-1', ?1, 'github:3', 1)",
            [T],
        )
        .unwrap();
    assert_reserved(core.send_text(T, "s1"));
    core.write_config("version = 3\n");
    assert_reserved(core.send_text(T, "s2"));
    assert!(!core.designated("another"));
}

#[tokio::test(flavor = "multi_thread")]
async fn start_record_read_failure_refuses() {
    let mut core = Harness::new();
    core.write_config("version = 3\n");
    core.database()
        .execute_batch("ALTER TABLE thread_root_starts RENAME TO unreadable_starts")
        .unwrap();
    assert_reserved(core.send_text("ordinary", "s1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn save_then_main_file_deleted_before_first_chat_still_refused() {
    let mut core = Harness::new();
    crate::areas::settings::save_as_owner_for_test(&core.config_dir(), &github(T));
    std::fs::remove_file(core.main_file()).unwrap();
    let before = core.written();
    assert_reserved(core.send_text(T, "s1"));
    assert_eq!(core.written(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn save_then_section_made_non_table_still_refused() {
    let mut core = Harness::new();
    crate::areas::settings::save_as_owner_for_test(&core.config_dir(), &github(T));
    core.write_config("version = 3\ngithub = 1\n");
    assert_reserved(core.send_text(T, "s1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_removal_releases_unstarted_thread() {
    let mut core = Harness::new();
    core.reserve(T);
    assert_reserved(core.send_text(T, "s1"));
    core.write_config("version = 3\n");
    let accepted = core.send_text(T, "s2").unwrap();
    core.waiting(run_of(&accepted)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_read_cannot_remove_known_designation() {
    let core = Harness::new();
    core.reserve(T);
    assert!(core.designated(T));
    core.write_config("version = 3\n");
    assert!(!core.designated(T), "the observed file releases it");
    std::fs::remove_file(core.main_file()).unwrap();
    assert!(core.designated(T), "an unobservable file releases nothing");
    core.write_config(&format!(
        "{}[github.bindings.hidden]\nintake_thread = 1\n",
        github("another")
    ));
    assert!(core.designated(T), "nor does an incompletely observed one");
}

#[tokio::test(flavor = "multi_thread")]
async fn config_deleted_restart_unstarted_thread_is_ordinary_and_holds_no_external_content() {
    let mut core = Harness::new();
    crate::areas::settings::save_as_owner_for_test(&core.config_dir(), &github(T));
    assert_reserved(core.send_text(T, "s1"));
    std::fs::remove_file(core.main_file()).unwrap();
    assert_reserved(core.send_text(T, "s2"));

    core.restart();
    let accepted = core.send_text(T, "s3").unwrap();
    let run = run_of(&accepted);
    core.waiting(run).await;
    let summary = core.runtime.inspect_agent(run).unwrap();
    assert_eq!(summary.role_name, Role::Orchestrator.name());
    let record = core
        .runtime
        .with_storage_reader(|db| db.run_context(&run.to_string()))
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        !record.config_json.contains("GithubIntake"),
        "{}",
        record.config_json
    );
    let history: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    let conversation = history
        .iter()
        .filter(|message| message.role != providers::Role::System)
        .flat_map(|message| &message.content)
        .map(|block| match block {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("only the user's input and the reply: {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(conversation.len(), 2, "{conversation:?}");
    assert!(conversation[0].contains("message s3"), "{conversation:?}");
    assert_eq!(conversation[1], "reply");
    let starts = core
        .runtime
        .with_storage_reader(|db| db.thread_root_starts(T))
        .unwrap()
        .unwrap();
    assert!(starts.iter().all(|start| start.intake_generation.is_none()));
}

#[tokio::test(flavor = "multi_thread")]
async fn config_deleted_restart_started_thread_stays_refused() {
    let mut core = Harness::new();
    crate::areas::settings::save_as_owner_for_test(&core.config_dir(), &github(T));
    let calls = resolve_intake(&mut core, |call| call == 1);
    let input = core.input(T, "s1");
    let events = core
        .host
        .service_mut()
        .submit_authorized(HostCommand::SendChat(input));
    let [HostEvent::ChatAccepted { run_id, .. }] = events.as_slice() else {
        panic!("accepted: {events:?}")
    };
    core.waiting(run_id.parse().unwrap()).await;
    assert_eq!(*calls.lock().unwrap(), 1);
    std::fs::remove_file(core.main_file()).unwrap();
    core.restart();
    let before = core.written();
    assert_reserved(core.send_text(T, "s2"));
    assert_eq!(core.written(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn thread_named_by_both_services_both_off_refused_not_ordinary() {
    let mut core = Harness::new();
    core.write_config(&format!(
        "{}{}",
        github(T),
        discord(T, &core.project(), false)
    ));
    let before = core.written();
    assert_reserved(core.send_text(T, "s1"));
    assert_eq!(core.written(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn discord_binding_in_include_naming_the_thread_does_not_release_it() {
    let mut core = Harness::new();
    core.write_config(&format!("include = [\"discord.toml\"]\n{}", github(T)));
    std::fs::write(
        core.config_dir().join("discord.toml"),
        discord(T, &core.project(), false),
    )
    .unwrap();
    assert_reserved(core.send_text(T, "s1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn unloadable_discord_settings_leave_github_designation_in_force() {
    let mut core = Harness::new();
    core.write_config(&format!("{}[discord]\nbindings = 1\n", github(T)));
    assert!(config::Config::load_discord_settings(&core.config_dir()).is_err());
    assert_reserved(core.send_text(T, "s1"));
}

impl Harness {
    /// An empty, dedicated intake thread of the project, as the sidebar and storage hold one.
    pub(super) fn intake_thread(&self, thread: &str) {
        let store = SidebarStore::new(self.config_dir().join("sidebar.json"));
        let lock = store.lock().unwrap();
        let mut document = store.read_unlocked().unwrap();
        let id = workspace_state::ProjectId::new(PROJECT);
        if document.sidebar.projects.iter().all(|found| found.id != id) {
            document
                .sidebar
                .add_project(id.clone(), "project", &self.project())
                .unwrap();
        }
        document
            .sidebar
            .threads
            .push(workspace_state::ThreadRecord::new(
                workspace_state::ThreadId::new(thread),
                id,
                "GitHub",
            ));
        store.write(&lock, &document).unwrap();
        self.storage
            .handle()
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: thread.into(),
                project_id: Some(PROJECT.into()),
                project_root: Some(self.project().to_string_lossy().into_owned()),
                chat_role: Some("Orchestrator".into()),
                created_at_ns: 1,
                updated_at_ns: 1,
                ..Default::default()
            }])
            .unwrap();
    }

    /// A file whose one enabled binding names `thread` for this core's project.
    pub(super) fn enabled_github(&self, thread: &str) -> String {
        format!(
            "version = 3\n[github.bindings.app]\nenabled = true\nproject_root = \"{}\"\nintake_thread = \"{thread}\"\nrepos = [\"octo/app\"]\n",
            self.project().display()
        )
    }

    pub(super) fn install(&self) -> Arc<GithubHost> {
        host::install(&self.runtime, &self.config_dir(), self.storage.handle())
    }

    /// Saves the file as the owner does, which the installed host observes.
    pub(super) fn save(&self, text: &str) {
        crate::areas::settings::save_as_owner_for_test(&self.config_dir(), text);
    }

    /// Loses the file, then starts over as a new core does: nothing this process saw remains.
    fn lose_config_and_restart(&self, host: Arc<GithubHost>) -> Arc<GithubHost> {
        std::fs::remove_file(self.main_file()).unwrap();
        host::forget_host_for_test(&self.config_dir(), &host);
        self.restart();
        self.install()
    }
}

/// A CLI invocation that would start a root on `thread`.
fn invocation(name: &str, project: &Path, thread: &str) -> Command {
    Command::Execution(ExecutionCommand::StartInvocation(StartInvocation {
        invocation: InvocationId::new(name).unwrap(),
        project_root: project.to_string_lossy().into_owned(),
        role: InvocationRole::Worker,
        prompt: "do the thing".into(),
        thread: Some(ThreadId::new(thread).unwrap()),
    }))
}

// Given: a thread that is a current GitHub intake and was never started
// When: a CLI invocation would start a root on it
// Then: it is refused before anything is written, and the thread still starts as an intake
#[tokio::test(flavor = "multi_thread")]
async fn cli_invocation_on_current_github_intake_thread_refused_without_root() {
    let mut core = Harness::new();
    core.intake_thread(T);
    core.write_config(&core.enabled_github(T));
    let _github = core.install();
    let _connection = core
        .host
        .connections()
        .open(ClientId::new("cli-1").unwrap());
    let before = core.written();

    let error = core
        .host
        .handle_command(
            invocation("reserved", &core.project(), T),
            Provenance::human(Surface::Cli, ClientId::new("cli-1").unwrap()),
        )
        .unwrap_err();

    assert_eq!(error.code, ErrorCode::PermissionDenied, "{error:?}");
    assert_eq!(error.message, REFUSAL);
    assert_eq!(core.written(), before);
    assert_eq!(core.host.service().restart_gate().running_invocations(), 0);
    let run = run_of(&core.send_text(T, "s1").unwrap());
    core.waiting(run).await;
    assert_eq!(
        core.runtime.saved_intake_kind(&run.to_string()),
        Some(IntakeKind::Github)
    );
}

// Given: a saved binding that names a thread
// When: the configuration file is lost and the core starts over
// Then: the stored binding keeps the thread reserved
#[tokio::test(flavor = "multi_thread")]
async fn bound_thread_stays_refused_after_config_loss_and_restart() {
    let mut core = Harness::new();
    let github = core.install();
    core.save(&core.enabled_github(T));
    let _github = core.lose_config_and_restart(github);
    let before = core.written();

    assert_reserved(core.send_text(T, "s1"));

    assert_eq!(core.written(), before);
}

// Given: a saved binding whose removal was then saved
// When: the configuration file is lost and the core starts over
// Then: the never started thread is an ordinary one and holds nothing of GitHub
#[tokio::test(flavor = "multi_thread")]
async fn observed_removal_releases_unstarted_bound_thread_after_restart() {
    let mut core = Harness::new();
    let github = core.install();
    core.save(&core.enabled_github(T));
    core.save("version = 3\n");
    let _github = core.lose_config_and_restart(github);

    let run = run_of(&core.send_text(T, "s1").unwrap());
    core.waiting(run).await;

    let starts = core
        .runtime
        .with_storage_reader(|db| db.thread_root_starts(T))
        .unwrap()
        .unwrap();
    assert!(starts.iter().all(|start| start.intake_generation.is_none()));
    assert_eq!(core.runtime.saved_intake_kind(&run.to_string()), None);
}

// Given: binding rows that cannot be read
// When: input arrives while the file decides alone and while it cannot be read
// Then: the rows are asked only in the second case, and their failure refuses
#[tokio::test(flavor = "multi_thread")]
async fn binding_row_read_failure_refuses() {
    let mut core = Harness::new();
    core.database()
        .execute_batch("ALTER TABLE github_binding_state RENAME TO unreadable_bindings")
        .unwrap();
    core.write_config("version = 3\n");
    assert!(!core.designated("ordinary"));

    std::fs::remove_file(core.main_file()).unwrap();

    assert_reserved(core.send_text("ordinary", "s1"));
}

// Given: a saved binding whose stored row is then damaged
// When: the configuration file is lost and the core starts over
// Then: the damaged row's thread stays reserved and another thread does not
#[tokio::test(flavor = "multi_thread")]
async fn damaged_binding_row_refuses_only_its_thread_after_config_loss() {
    let mut core = Harness::new();
    let github = core.install();
    core.save(&core.enabled_github(T));
    let database = core.database();
    database
        .pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    assert_eq!(
        database
            .execute("UPDATE github_binding_state SET removed = 2", [])
            .unwrap(),
        1
    );
    std::fs::remove_file(core.main_file()).unwrap();
    host::forget_host_for_test(&core.config_dir(), &github);
    core.restart();

    assert_reserved(core.send_text(T, "s1"));
    let run = run_of(&core.send_text("unrelated", "s2").unwrap());
    core.waiting(run).await;
}

// Given: a hand edit adding a closed binding that the observation is the first to see
// When: the file is then lost, in the same process
// Then: the thread it named stays reserved, though no row was stored
#[tokio::test(flavor = "multi_thread")]
async fn closed_binding_first_seen_by_observe_stays_refused_after_file_loss() {
    let mut core = Harness::new();
    core.write_config("version = 3\n");
    designation::seed(&core.config_dir());
    let github = core.install();
    core.write_config(&format!("{}surprise = 1\n", core.enabled_github(T)));
    github.observe().unwrap();
    assert_eq!(core.rows("github_binding_state"), 0);
    std::fs::remove_file(core.main_file()).unwrap();

    assert_reserved(core.send_text(T, "s1"));
}

// Given: a hand edit adding a disabled binding that only the intake question reads
// When: the file is then lost
// Then: the thread it named stays reserved
#[tokio::test(flavor = "multi_thread")]
async fn intake_question_remembers_the_thread_it_saw_named() {
    let core = Harness::new();
    let _github = core.install();
    core.write_config(
        &core
            .enabled_github(T)
            .replace("enabled = true", "enabled = false"),
    );
    assert!(host::intake_config(&core.config_dir(), T).is_none());
    assert_eq!(core.rows("github_binding_state"), 0);
    std::fs::remove_file(core.main_file()).unwrap();

    assert!(core.designated(T));
}
