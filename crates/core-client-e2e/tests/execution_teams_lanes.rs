//! The desktop (the CEF GUI crate's shared connection and features, drawn and clicked with
//! egui_kittest) and a Web client against the production core composition
//! (`BootstrappedHost`, so the areas run their own event tasks): a click on the screen
//! reaches the core, what the core did comes back to the screen, and the Web client agrees.
//! Only the model and the per-run sandbox are replaced. The execution and lanes
//! screens never start a CEF browser, so none is started here.
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use event_bus::{AgentRunPhase, EventKind, EventReceiver, LifecycleEvent};
use gui::core_client::{
    CoreClientScreen, Shared,
    connection::{Action, serve},
    features::{
        Feature, FeatureAction, FeatureError, FeatureId, FeatureReply, FeatureRequest, FeatureView,
        Selection,
    },
};
use workbench_client::{UnixTransport, WorkbenchClient};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::commands::{
    Command, ComposerRole, ContinueChat, ObservedStop, SendChat, StopChat, ThreadTarget,
};
use workbench_protocol::namespaces::{
    ConversationCommand, ExecutionCommand, ExecutionQuery, ExecutionReply, LanesQuery, LanesReply,
    WorkspaceQuery, WorkspaceReply,
    execution::{GoalPhase, RunDetailsQuery, RunScope},
    lanes::ListLanes,
};
use workbench_protocol::views::RunSummary;
use workbench_protocol::{envelope::*, ids::*, queries::*};

/// Every turn only says it is idle, so a conversation run saves its context and waits. While
/// the gate (`.1`) is closed a turn does not answer at all: its run stays live and running.
struct HeldModel(
    tokio::sync::Notify,
    tokio::sync::watch::Sender<bool>,
    std::sync::atomic::AtomicUsize,
    /// A script for the learning passes, when a test wants them to go all the way through.
    Mutex<Option<Arc<LearningScript>>>,
    /// A script for a lane's question and its lead's answer, when a test wants the model's
    /// tool calls and not a call into the runtime.
    Mutex<Option<Arc<QuestionScript>>>,
    /// A script that plans, opens lanes and delegates for the lead's board.
    Mutex<Option<Arc<lead_board::BoardScript>>>,
    /// The tool calls a test gives to a run, for the reports' references.
    Mutex<Option<Arc<report_refs::RefScript>>>,
);

#[async_trait]
impl runtime::AgentModel for HeldModel {
    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        _: runtime::Role,
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        let script = self.3.lock().unwrap().clone();
        if let Some(script) = script
            && let Some(response) = script
                .respond(invocation.category.as_deref(), messages)
                .await
        {
            return Ok(response);
        }
        let script = self.4.lock().unwrap().clone();
        if let Some(script) = script
            && let Some(response) = script.respond(&invocation.run_id, messages).await
        {
            return Ok(response);
        }
        let script = self.5.lock().unwrap().clone();
        if let Some(script) = script
            && let Some(response) = script.respond(&invocation.run_id, messages)
        {
            return Ok(response);
        }
        let script = self.6.lock().unwrap().clone();
        if let Some(script) = script
            && let Some(response) = script.respond(&invocation.run_id, messages).await
        {
            return Ok(response);
        }
        self.2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.notify_one();
        let _ = self.1.subscribe().wait_for(|open| *open).await;
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "idle".into(),
                }],
            },
            usage: Default::default(),
            finish_reason: providers::FinishReason::Stop,
        })
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "idle-model".into()
    }
}

/// The learning passes of one source, answered tool call by tool call. The extraction and
/// the review each stay held at their model until their gate (`extract_gate`,
/// `review_gate`) is opened, so a test decides when each stage begins and ends.
struct LearningScript {
    source: String,
    extract_gate: tokio::sync::watch::Sender<bool>,
    review_gate: tokio::sync::watch::Sender<bool>,
}

impl LearningScript {
    fn new(source: String) -> Self {
        Self {
            source,
            extract_gate: tokio::sync::watch::channel(false).0,
            review_gate: tokio::sync::watch::channel(false).0,
        }
    }

    fn call(id: &str, name: &str, input: serde_json::Value) -> providers::ChatResponse {
        Self::reply(
            providers::ContentBlock::ToolUse {
                id: id.into(),
                name: name.into(),
                input,
            },
            providers::FinishReason::ToolUse,
        )
    }

    fn reply(
        block: providers::ContentBlock,
        finish_reason: providers::FinishReason,
    ) -> providers::ChatResponse {
        providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![block],
            },
            usage: Default::default(),
            finish_reason,
        }
    }

    /// The JSON result of the tool call `id`, once the pass has made it.
    fn result(messages: &[providers::Message], id: &str) -> Option<serde_json::Value> {
        messages
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                providers::ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } if tool_call_id == id => match &content[0] {
                    providers::ToolResultContent::Text { text } => serde_json::from_str(text).ok(),
                    _ => None,
                },
                _ => None,
            })
    }

    async fn respond(
        &self,
        category: Option<&str>,
        messages: &[providers::Message],
    ) -> Option<providers::ChatResponse> {
        match category {
            Some("lesson") => {
                let _ = self.extract_gate.subscribe().wait_for(|open| *open).await;
                let Some(source) = Self::result(messages, "source") else {
                    return Some(Self::call(
                        "source",
                        "inspect_learning_source",
                        serde_json::json!({"run_id": self.source}),
                    ));
                };
                if Self::result(messages, "stack").is_none() {
                    let reference = source["records"].as_array()?.last()?["reference"].clone();
                    return Some(Self::call(
                        "stack",
                        "stack_lesson_candidate",
                        serde_json::json!({"content":"Keep an explicit drain barrier",
                            "evidence_refs":[reference], "scope":"harness"}),
                    ));
                }
            }
            Some("lesson_review") => {
                let _ = self.review_gate.subscribe().wait_for(|open| *open).await;
                if Self::result(messages, "list").is_none() {
                    return Some(Self::call(
                        "list",
                        "list_lesson_candidates",
                        serde_json::json!({}),
                    ));
                }
                if Self::result(messages, "source").is_none() {
                    return Some(Self::call(
                        "source",
                        "inspect_learning_source",
                        serde_json::json!({"run_id": self.source}),
                    ));
                }
                if Self::result(messages, "review").is_none() {
                    let listed = Self::result(messages, "list")?;
                    let candidate = &listed["candidates"][0];
                    return Some(Self::call(
                        "review",
                        "submit_lesson_review",
                        serde_json::json!({"candidate_id":candidate["id"], "verdict":"approve",
                            "rationale":"Checked recorded source",
                            "evidence_refs":candidate["evidence_refs"]}),
                    ));
                }
            }
            _ => return None,
        }
        Some(Self::reply(
            providers::ContentBlock::Text {
                text: "Done".into(),
            },
            providers::FinishReason::Stop,
        ))
    }
}

/// One lane asking its lead a question through `ask_user`, and the lead handing it to the user
/// through `lane_questions` and `lane_answer(route_to_user)`, as a model would. Every other
/// turn of every run is idle. The lead acts once the question exists and `lead_gate` is open,
/// so a test reads the question while the lead still holds it.
struct QuestionScript {
    asker: String,
    lead: String,
    lead_gate: tokio::sync::watch::Sender<bool>,
    asked: tokio::sync::Notify,
    asked_flag: std::sync::atomic::AtomicBool,
    routed: tokio::sync::Notify,
}

impl QuestionScript {
    fn new(asker: runtime::RunId, lead: runtime::RunId) -> Self {
        Self {
            asker: asker.to_string(),
            lead: lead.to_string(),
            lead_gate: tokio::sync::watch::channel(false).0,
            asked: tokio::sync::Notify::new(),
            asked_flag: std::sync::atomic::AtomicBool::new(false),
            routed: tokio::sync::Notify::new(),
        }
    }

    /// Whether the run's context holds the result of its tool call `id`, whatever the result.
    fn has_result(messages: &[providers::Message], id: &str) -> bool {
        messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| {
                matches!(block, providers::ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == id)
            })
    }

    async fn respond(
        &self,
        run: &str,
        messages: &[providers::Message],
    ) -> Option<providers::ChatResponse> {
        if run == self.asker {
            if !Self::has_result(messages, "ask") {
                return Some(LearningScript::call(
                    "ask",
                    "ask_user",
                    serde_json::json!({"title":"Which scope?","questions":[
                        {"heading":"Scope","body":"which scope?","blocking":false}]}),
                ));
            }
            // The result is in the context: the question is stored.
            self.asked_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.asked.notify_one();
        } else if run == self.lead && self.asked_flag.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = self.lead_gate.subscribe().wait_for(|open| *open).await;
            let Some(listed) = LearningScript::result(messages, "list") else {
                return Some(LearningScript::call(
                    "list",
                    "lane_questions",
                    serde_json::json!({}),
                ));
            };
            if !Self::has_result(messages, "route") {
                let question = &listed["questions"][0];
                return Some(LearningScript::call(
                    "route",
                    "lane_answer",
                    serde_json::json!({
                        "group_id": question["group_id"],
                        "management_revision": question["management_revision"],
                        "routing_revision": question["routing_revision"],
                        "operation_id": "e2e-route",
                        "action": {"kind": "route_to_user", "note": "needs the user"}
                    }),
                ));
            }
            self.routed.notify_one();
        }
        None
    }
}

/// The runs' sandbox is not what is under test, and bwrap is not available everywhere.
struct Unisolated;

impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

#[path = "execution_teams_lanes/decisions.rs"]
mod decisions;
#[path = "execution_teams_lanes/lane_move.rs"]
mod lane_move;
#[path = "execution_teams_lanes/lanes_board.rs"]
mod lanes_board;
#[path = "execution_teams_lanes/lead_board.rs"]
mod lead_board;
#[path = "execution_teams_lanes/report_refs.rs"]
mod report_refs;

const LEAD: &str = "lead";
const OBJECTIVE: &str = "e2e objective";

struct World {
    boot: BootstrappedHost,
    backend: Arc<evorch_core::backend::HostBackend>,
    model: Arc<HeldModel>,
    project: ProjectId,
    lead: runtime::RunId,
    shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Sender<Action>,
    root: String,
    socket: std::path::PathBuf,
    http: reqwest::Client,
    _instance: evorch_core::instance::Instance,
    // Dropped last: the sockets and the database live below it.
    _web: workbench_web::WebServer,
    _dir: test_socket_dir::SplitDir,
}

fn brief() -> event_bus::LaneBrief {
    brief_of(OBJECTIVE)
}

fn brief_of(objective: &str) -> event_bus::LaneBrief {
    serde_json::from_value(serde_json::json!({
        "objective": objective, "inputs": [], "deliverables": ["patch"],
        "acceptance_criteria": ["review"], "constraints": [], "workspace": {},
        "report_policy": "attached"
    }))
    .unwrap()
}

fn request(
    backend: &evorch_core::backend::HostBackend,
    id: &str,
    body: RequestBody,
) -> ReplyPayload {
    let reply = backend.request(
        RequestEnvelope {
            request_id: RequestId::new(id).unwrap(),
            session_id: SessionId::new("session").unwrap(),
            body,
        },
        Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
    );
    match reply.result {
        ReplyResult::Success(payload) => payload,
        ReplyResult::Error(error) => panic!("{id} failed: {error:?}"),
    }
}

/// Start a chat of `thread` the way a client does.
fn start_chat(
    backend: &evorch_core::backend::HostBackend,
    project: &ProjectId,
    thread: &str,
) -> runtime::RunId {
    let ReplyPayload::Command(reply) = request(
        backend,
        &format!("start-{thread}"),
        RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(
            SendChat {
                project: project.clone(),
                thread: ThreadId::new(thread).unwrap(),
                submission_id: SubmissionId::new(format!("sub-{thread}")).unwrap(),
                composer_role: ComposerRole::Orchestrator,
                text: "coordinate".into(),
                skills: Vec::new(),
                attachments: Vec::new(),
                model_preference: None,
                fork_seed: None,
                thread_review: None,
            },
        ))),
    ) else {
        panic!("expected a command reply");
    };
    reply.run_id.unwrap().as_str().parse().unwrap()
}

impl World {
    async fn web(&self, id: &str, query: Query) -> QueryReply {
        let reply: ReplyEnvelope = self
            .http
            .post(format!("{}/api/v1/request", self.root))
            .header("Origin", &self.root)
            .json(&RequestEnvelope {
                request_id: RequestId::new(id).unwrap(),
                session_id: SessionId::new("web").unwrap(),
                body: RequestBody::Query(query),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        match reply.result {
            ReplyResult::Success(ReplyPayload::Query(reply)) => reply,
            other => panic!("{other:?}"),
        }
    }

    /// A command sent as the Web client sends it.
    async fn web_command(&self, id: &str, command: Command) -> ReplyPayload {
        let reply: ReplyEnvelope = self
            .http
            .post(format!("{}/api/v1/request", self.root))
            .header("Origin", &self.root)
            .json(&RequestEnvelope {
                request_id: RequestId::new(id).unwrap(),
                session_id: SessionId::new("web").unwrap(),
                body: RequestBody::Command(command),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        match reply.result {
            ReplyResult::Success(payload) => payload,
            other => panic!("{other:?}"),
        }
    }

    async fn web_lanes(
        &self,
        id: &str,
        detached: bool,
    ) -> workbench_protocol::namespaces::lanes::LanePage {
        let QueryReply::Lanes(LanesReply::Lanes(page)) = self
            .web(
                id,
                Query::Lanes(LanesQuery::ListLanes(ListLanes {
                    lead_thread: ThreadId::new(LEAD).unwrap(),
                    policy: None,
                    detached,
                    page: Default::default(),
                })),
            )
            .await
        else {
            panic!("lanes expected");
        };
        page
    }

    async fn web_execution(
        &self,
        id: &str,
    ) -> workbench_protocol::namespaces::execution::ThreadExecution {
        let QueryReply::Execution(ExecutionReply::ThreadExecution(execution)) = self
            .web(
                id,
                Query::Execution(ExecutionQuery::GetThreadExecution(ThreadTarget {
                    thread: ThreadId::new(LEAD).unwrap(),
                })),
            )
            .await
        else {
            panic!("thread execution expected");
        };
        *execution
    }
}

/// A new desktop connection to the core, the way a started (or restarted) GUI makes it.
async fn connect_gui(
    socket: std::path::PathBuf,
    root_dir: &std::path::Path,
) -> (Arc<Mutex<Shared>>, tokio::sync::mpsc::Sender<Action>) {
    let identity = core_instance::ConfigIdentity::new(&root_dir.join("gui-identity")).unwrap();
    let launcher = core_launcher::Launcher::with_socket(
        identity,
        core_launcher::CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
        gui::core_client::client_config(),
        socket,
    )
    .unwrap();
    let (actions, rx) = tokio::sync::mpsc::channel(64);
    let shared = Arc::new(Mutex::new(Shared::default()));
    tokio::spawn(serve(
        launcher,
        rx,
        shared.clone(),
        egui::Context::default(),
    ));
    let changed = shared.lock().unwrap().changed.clone();
    loop {
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        if shared.lock().unwrap().connected {
            break;
        }
        notification.await;
    }
    (shared, actions)
}

/// Until the GUI's projection holds every run of `runs`. A window drawn after that opens a
/// subagent pane for each of them at once, as it does for subagents found running.
async fn cached(shared: &Arc<Mutex<Shared>>, runs: &[runtime::RunId]) {
    let changed = shared.lock().unwrap().changed.clone();
    loop {
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        let held = {
            let state = shared.lock().unwrap();
            runs.iter()
                .all(|run| state.cache.runs.contains_key(&run.to_string()))
        };
        if held {
            return;
        }
        notification.await;
    }
}

/// Waits until `run` has finished its turn and waits for input, which is when its context is saved.
async fn waiting(runtime: &runtime::AgentRuntime, run: runtime::RunId) {
    // Subscribe before reading the current phase so an in-flight transition cannot be missed.
    let mut events = runtime.event_bus().subscribe();
    if let Ok(agent) = runtime.inspect_agent(run) {
        if agent.phase == AgentRunPhase::Waiting {
            return;
        }
        assert_live_phase(run, agent.phase, AgentRunPhase::Waiting);
    }
    phase_changed(&mut events, run, AgentRunPhase::Waiting).await;
}

fn assert_live_phase(run: runtime::RunId, phase: AgentRunPhase, expected: AgentRunPhase) {
    assert!(
        !matches!(
            phase,
            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
        ),
        "{run} reached {phase:?} while waiting for {expected:?}"
    );
}

async fn phase_changed(events: &mut EventReceiver, run: runtime::RunId, phase: AgentRunPhase) {
    let id = run.to_string();
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            events.recv().await.unwrap().kind
            && run_id == id
        {
            if to == phase {
                return;
            }
            assert_live_phase(run, to, phase);
        }
    }
}

/// Until the model has been asked `turns` times in all: every run that was started is then in
/// its (held) turn.
async fn turns_reached(model: &HeldModel, turns: usize) {
    while model.2.load(std::sync::atomic::Ordering::SeqCst) < turns {
        model.0.notified().await;
    }
}

/// Until the run is in its turn (the held model does not answer), so that its state, and with
/// it a listing's snapshot, no longer changes.
async fn running(runtime: &runtime::AgentRuntime, run: runtime::RunId) {
    while runtime.inspect_agent(run).map(|agent| agent.phase).ok()
        != Some(event_bus::AgentRunPhase::Running)
    {
        tokio::task::yield_now().await;
    }
}

async fn start() -> World {
    start_with_config(None).await
}

/// As [`start`], with a `config.toml` the core reads when it boots.
async fn start_with_config(config: Option<&str>) -> World {
    start_core(config, None).await
}

async fn start_core(
    config: Option<&str>,
    pull_requests: Option<workbench_host::bootstrap::lane_pr::PullRequestAdapters>,
) -> World {
    // The sockets live below the directory, so the path stays short.
    let dir = test_socket_dir::SplitDir::new();
    let root_dir = dir.path().canonicalize().unwrap();
    std::fs::write(
        root_dir.join("sidebar.json"),
        serde_json::json!({"version":workspace_state::SIDEBAR_SCHEMA_VERSION,"projects":[],"threads":[]}).to_string(),
    )
    .unwrap();
    if let Some(config) = config {
        std::fs::write(root_dir.join("config.toml"), config).unwrap();
    }
    let model = Arc::new(HeldModel(
        tokio::sync::Notify::new(),
        tokio::sync::watch::channel(true).0,
        std::sync::atomic::AtomicUsize::new(0),
        Mutex::new(None),
        Mutex::new(None),
        Mutex::new(None),
        Mutex::new(None),
    ));
    let options = BootstrapOptions {
        config_dir: root_dir.clone(),
        project_root: root_dir.clone(),
        ownership_root: dir.sockets().to_path_buf(),
    };
    let seams = TestSeams {
        model: model.clone(),
        sandbox: Arc::new(Unisolated),
    };
    let boot = match pull_requests {
        Some(adapters) => BootstrappedHost::open_with_service_seams(options, seams, adapters).await,
        None => BootstrappedHost::open_with_test_seams(options, seams).await,
    }
    .unwrap();

    let identity = core_instance::ConfigIdentity::new(&root_dir.join("gui-identity")).unwrap();
    let instance = evorch_core::instance::Instance::acquire(
        &core_instance::LaunchGuard::acquire(&identity).unwrap(),
        dir.sockets(),
    )
    .unwrap();
    let backend = Arc::new(evorch_core::backend::HostBackend::new(
        boot.host.clone(),
        instance.identity.clone(),
    ));
    let world_parts = (boot, backend, model);
    let listener = instance.bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let socket_backend = world_parts.1.clone();
    tokio::spawn(async move {
        let _keep = _stop;
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let backend = socket_backend.clone();
            let stopped = stopped.clone();
            tokio::spawn(async move {
                let _ = evorch_core::unix::connection(stream, backend, stopped).await;
            });
        }
    });
    let socket = instance.socket.clone();
    let (shared, actions) = connect_gui(socket.clone(), &root_dir).await;
    let web_server = workbench_web::WebServer::start(
        workbench_web::WebServerConfig {
            enabled: true,
            bind: ([127, 0, 0, 1], 0).into(),
            ..Default::default()
        },
        world_parts.1.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    let root = format!("http://{}", web_server.local_addr());

    let (boot, backend, model) = world_parts;
    let ReplyPayload::Query(QueryReply::Workspace(WorkspaceReply::Projects(projects))) = request(
        &backend,
        "projects",
        RequestBody::Query(Query::Workspace(WorkspaceQuery::ListProjects(
            Default::default(),
        ))),
    ) else {
        panic!("expected the project list");
    };
    let project = projects.items[0].id.clone();
    let lead = start_chat(&backend, &project, LEAD);
    model.0.notified().await;
    waiting(&boot.runtime, lead).await;
    World {
        boot,
        backend,
        model,
        project,
        lead,
        shared,
        actions,
        root,
        socket,
        http: reqwest::Client::new(),
        _instance: instance,
        _web: web_server,
        _dir: dir,
    }
}

impl World {
    /// A GUI that connects after the core already holds state: what a restarted window sees.
    async fn restarted_desktop(&self) -> Desktop {
        let (shared, actions) = connect_gui(self.socket.clone(), self._dir.path()).await;
        Desktop::new(shared, actions, self.project.clone())
    }

    fn desktop(&self) -> Desktop {
        Desktop::new(
            self.shared.clone(),
            self.actions.clone(),
            self.project.clone(),
        )
    }
}

/// How long one drawn frame lasts, as a running app's. egui_kittest's default (a quarter
/// of a second) is also each frame's predicted time, which egui takes off every delayed
/// repaint: a delay under a quarter second, such as the theme spinner's
/// (`theme::widgets::paint_spinner`) or a poll's, would read as a frame asked for at once,
/// and a wait would draw for ever while subagents run.
const FRAME: f32 = 1.0 / 60.0;

/// How many steps [`Desktop::flush`] runs: the second lays out what the first measured.
/// A step draws one frame per queued event, so this is the frame count only when nothing
/// is queued, as inside [`Desktop::until`].
const FRAMES_PER_FLUSH: usize = 2;

/// How many frames a click waits at most for its target to hold still under the pointer.
const SETTLE_FRAMES: usize = 10;

/// How many frames in a row a wait draws, the screen asking for each at once, before it
/// names itself as a wait that may never end.
const FRAMES_BEFORE_NOTICE: usize = 1000;

enum Paging {
    DetachedLanes,
    Subagents(RunId),
}

impl Paging {
    fn matches_next(&self, query: &Query) -> bool {
        match (self, query) {
            (Self::DetachedLanes, Query::Lanes(LanesQuery::ListLanes(list))) => {
                list.detached && list.lead_thread.as_str() == LEAD && list.page.cursor.is_some()
            }
            (Self::Subagents(parent), Query::Execution(ExecutionQuery::ListRunDetails(list))) => {
                list.thread.as_str() == LEAD
                    && matches!(&list.scope, RunScope::Children { parent: run } if run == parent)
                    && list.page.cursor.is_some()
            }
            _ => false,
        }
    }
}

/// The desktop's feature screens, drawn and clicked with egui_kittest. Every wait is on a
/// change the connection reported or on a frame the screen asked for at once; a repaint
/// the screen asked for after a delay (the theme spinner's, a poll's) is not followed, so
/// no wait may depend on one. egui's own `egui::Spinner` (`ui.spinner()`) asks for its
/// next frame at once instead, so a wait keeps drawing while one is on screen and names
/// itself after [`FRAMES_BEFORE_NOTICE`] frames.
struct Desktop {
    harness: Harness<'static>,
    shared: Arc<Mutex<Shared>>,
    thread: Arc<Mutex<Option<String>>>,
    asked: Arc<Mutex<Vec<FeatureAction>>>,
    actions: tokio::sync::mpsc::Sender<Action>,
    /// Set when the whole page is drawn: what the page asked for, before it reaches the core.
    inbox: Option<tokio::sync::mpsc::Receiver<Action>>,
    /// The commands the page asked for and that were not sent (the page's own controls).
    commands: Vec<&'static str>,
    /// The commands the features sent to the core, by name, for a wait's report.
    sent: Vec<String>,
    page_to_hold: Option<Paging>,
    held_page: Option<FeatureAction>,
    /// Whether a Stop the page asked for reaches the actor; otherwise it is kept in `held_stops`.
    forward_stops: bool,
    held_stops: Vec<Action>,
    /// A check of every frame the lead's board is drawn in.
    board: Arc<lead_board::BoardWatch>,
    /// Whether an answer the page sends reaches the actor.
    forward_answers: bool,
    /// The data reads the page asked for.
    data_reads: usize,
    /// The page's own queue, to fill it.
    outbox: Option<tokio::sync::mpsc::Sender<Action>>,
    /// Whether a decision on an approval the page sends reaches the actor.
    forward_approvals: bool,
    /// The lane of each detail read the features asked for.
    lane_reads: Vec<String>,
    /// One lane detail read that is answered only when the test releases it.
    held_reply: Option<HeldReply>,
    /// While set, the card snapshot reads the page asks for are kept here, unsent.
    held_snapshots: Option<Vec<Action>>,
}

/// A lane's next detail read, taken off the queue and answered over a connection of the test's
/// own, so that the screen gets the answer only when the test hands it over.
struct HeldReply {
    lane: String,
    client: WorkbenchClient,
    answer: Option<(u64, FeatureReply)>,
}

/// How a whole page is opened.
struct PageOptions {
    /// The room of the queue the page sends into.
    capacity: usize,
    /// Draw the page as the Web does.
    web: Option<gui::core_client::web_shell::WebShell>,
}

impl Default for PageOptions {
    fn default() -> Self {
        Self {
            capacity: 64,
            web: None,
        }
    }
}

impl Desktop {
    /// The whole window the client draws (the area tabs and the conversation beside them)
    /// for `thread`. Its queries reach the core; its commands are only recorded.
    fn page(
        shared: Arc<Mutex<Shared>>,
        actions: tokio::sync::mpsc::Sender<Action>,
        project: ProjectId,
        thread: &str,
    ) -> Self {
        Self::page_with(shared, actions, project, thread, PageOptions::default())
    }

    fn page_with(
        shared: Arc<Mutex<Shared>>,
        actions: tokio::sync::mpsc::Sender<Action>,
        project: ProjectId,
        thread: &str,
        options: PageOptions,
    ) -> Self {
        let (outbox, inbox) = tokio::sync::mpsc::channel(options.capacity);
        let mut screen = CoreClientScreen::new(
            shared.clone(),
            outbox.clone(),
            Some(project),
            Some(ThreadId::new(thread).unwrap()),
        )
        .without_first_run_onboarding();
        if let Some(web) = options.web {
            screen = screen.with_web_shell(web);
        }
        let harness = Harness::builder()
            // egui_dock 0.23 draws its separators as unnamed splitters.
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .with_size(egui::vec2(1024.0, 768.0))
            .with_step_dt(FRAME)
            .build_ui(move |ui| screen.ui(ui));
        Self {
            harness,
            shared,
            thread: Arc::new(Mutex::new(None)),
            asked: Arc::new(Mutex::new(Vec::new())),
            actions,
            inbox: Some(inbox),
            commands: Vec::new(),
            sent: Vec::new(),
            page_to_hold: None,
            held_page: None,
            forward_stops: false,
            held_stops: Vec::new(),
            board: Default::default(),
            forward_answers: false,
            data_reads: 0,
            outbox: Some(outbox),
            forward_approvals: false,
            lane_reads: Vec::new(),
            held_reply: None,
            held_snapshots: None,
        }
    }

    fn new(
        shared: Arc<Mutex<Shared>>,
        actions: tokio::sync::mpsc::Sender<Action>,
        project: ProjectId,
    ) -> Self {
        let thread = Arc::new(Mutex::new(None::<String>));
        let asked = Arc::new(Mutex::new(Vec::new()));
        shared.lock().unwrap().skip_first_run_onboarding();
        let board = Arc::new(lead_board::BoardWatch::default());
        let harness = {
            let (shared, thread, asked) = (shared.clone(), thread.clone(), asked.clone());
            let board = board.clone();
            Harness::builder()
                // egui_dock 0.23 draws its separators as unnamed splitters.
                .with_accessibility_check(false)
                .allow_missing_glyphs()
                .with_size(egui::vec2(1024.0, 768.0))
                .with_step_dt(FRAME)
                .build_ui(move |ui| {
                    let selection = Selection {
                        project: Some(project.clone()),
                        thread: thread
                            .lock()
                            .unwrap()
                            .as_deref()
                            .map(|id| ThreadId::new(id).unwrap()),
                    };
                    let mut state = shared.lock().unwrap();
                    let state = &mut *state;
                    let view = FeatureView {
                        reads_held: false,
                        connected: state.connected,
                        capabilities: &state.capabilities,
                        cache: &state.cache,
                        selection: &selection,
                    };
                    let frame = state.features.render(ui, view);
                    board.after_frame(&state.features, &state.cache);
                    asked.lock().unwrap().extend(frame.actions);
                })
        };
        Self {
            harness,
            shared,
            thread,
            asked,
            actions,
            inbox: None,
            commands: Vec::new(),
            sent: Vec::new(),
            page_to_hold: None,
            held_page: None,
            forward_stops: false,
            held_stops: Vec::new(),
            board,
            forward_answers: false,
            data_reads: 0,
            outbox: None,
            forward_approvals: false,
            lane_reads: Vec::new(),
            held_reply: None,
            held_snapshots: None,
        }
    }

    fn select(&self, thread: &str) {
        *self.thread.lock().unwrap() = Some(thread.to_owned());
    }

    async fn flush(&mut self) {
        self.harness.run_steps(FRAMES_PER_FLUSH);
        let asked = std::mem::take(&mut *self.asked.lock().unwrap());
        for action in asked {
            if let FeatureRequest::Query(query) = &action.request
                && self
                    .page_to_hold
                    .as_ref()
                    .is_some_and(|page| page.matches_next(query))
            {
                assert!(
                    self.held_page.replace(action).is_none(),
                    "duplicate page read"
                );
                continue;
            }
            if let FeatureRequest::Command(command) = &action.request {
                self.sent.push(command_name(command));
            }
            self.actions.send(Action::Feature(action)).await.unwrap();
        }
        if let Some(inbox) = self.inbox.as_mut() {
            while let Ok(action) = inbox.try_recv() {
                if let Some(held) = self.held_snapshots.as_mut()
                    && action.snapshot_read().is_some()
                {
                    held.push(action);
                    continue;
                }
                match &action {
                    Action::Command {
                        command: Command::Conversation(ConversationCommand::ContinueChat(_)),
                        ..
                    } => self.commands.push("continue"),
                    Action::Command {
                        command: Command::Execution(ExecutionCommand::StopChat(_)),
                        ..
                    } => {
                        self.commands.push("stop");
                        if self.forward_stops {
                            self.actions.send(action).await.unwrap();
                        } else {
                            self.held_stops.push(action);
                        }
                    }
                    Action::Command {
                        command:
                            Command::Conversation(
                                ConversationCommand::SendChat(_)
                                | ConversationCommand::CreateExecution(_),
                            ),
                        ..
                    } => self.commands.push("send"),
                    Action::Command {
                        command:
                            Command::Questions(
                                workbench_protocol::namespaces::QuestionsCommand::AnswerUserQuestionGroup(
                                    _,
                                ),
                            ),
                        ..
                    } if self.forward_answers => {
                        self.commands.push("answer");
                        self.actions.send(action).await.unwrap();
                    }
                    Action::Command {
                        command: Command::Approvals(_),
                        ..
                    } if self.forward_approvals => {
                        self.commands.push("decide");
                        self.actions.send(action).await.unwrap();
                    }
                    Action::Command { .. } => self.commands.push("other"),
                    Action::Data(_) => {
                        self.data_reads += 1;
                        self.actions.send(action).await.unwrap();
                    }
                    Action::Feature(feature) => {
                        if let FeatureRequest::Command(command) = &feature.request {
                            self.sent.push(command_name(command));
                        }
                        if let FeatureRequest::Query(query @ Query::Lanes(LanesQuery::GetLane { lane_id })) =
                            &feature.request
                        {
                            self.lane_reads.push(lane_id.to_string());
                            if let Some(held) = self.held_reply.as_mut()
                                && held.lane == lane_id.as_str()
                                && held.answer.is_none()
                            {
                                self.shared
                                    .lock()
                                    .unwrap()
                                    .features
                                    .lanes_mut()
                                    .expect("the lanes feature")
                                    .query_sending(feature.tag);
                                let reply = held.client.query(query.clone()).await;
                                held.answer = Some((
                                    feature.tag,
                                    FeatureReply::Query(
                                        reply.map_err(|error| FeatureError::new(error.to_string())),
                                    ),
                                ));
                                continue;
                            }
                        }
                        self.actions.send(action).await.unwrap();
                    }
                    _ => self.actions.send(action).await.unwrap(),
                }
            }
        }
    }

    /// Holds back the answer of the next detail read of `lane`.
    async fn hold_reply(&mut self, lane: &str, socket: &std::path::Path) {
        let client = WorkbenchClient::connect(
            UnixTransport::connect(socket).await.unwrap(),
            gui::core_client::client_config(),
        )
        .await
        .unwrap();
        self.held_reply = Some(HeldReply {
            lane: lane.to_owned(),
            client,
            answer: None,
        });
    }

    /// Hands the held answer to the screen.
    async fn release_reply(&mut self) {
        let (tag, reply) = self
            .held_reply
            .take()
            .and_then(|held| held.answer)
            .expect("a read was held");
        self.shared
            .lock()
            .unwrap()
            .features
            .reply(FeatureId::Lanes, tag, reply);
        self.flush().await;
    }

    fn shows(&self, label: &str) -> bool {
        self.harness.query_all_by_label(label).next().is_some()
    }

    // The first record-issues reply can remove a line above the lane rows and change
    // their egui widget IDs between pointer down and up, losing the click (#2373).
    fn lane_notices_loaded(&self) -> bool {
        !self.shows("Reading lane notices to check…")
    }

    fn shows_part(&self, part: &str) -> bool {
        self.harness
            .query_all_by_label_contains(part)
            .next()
            .is_some()
    }

    /// Draws the screen again on each change the connection reports, and again at once while
    /// the screen asks for another frame at once (a layout that settles a frame later, a
    /// tab opened by the frame before, a request that waited for room, egui's own
    /// `egui::Spinner`), until `done`. A repaint asked for after a delay (the theme
    /// spinner's, a poll's) is deliberately not followed: `done` must not depend on one.
    /// It has no time limit of its own: a wait that is never met is stopped by the test runner, and so that the run then names it, the wait
    /// prints its caller's line, the status and the commands recorded so far whenever it
    /// blocks on the connection with those changed since it last printed them, and when
    /// it has drawn [`FRAMES_BEFORE_NOTICE`] frames in a row without blocking.
    #[track_caller]
    fn until<'d>(
        &'d mut self,
        done: impl Fn(&Desktop) -> bool + 'd,
    ) -> impl std::future::Future<Output = ()> + 'd {
        let waited_at = std::panic::Location::caller();
        async move {
            let changed = self.shared.lock().unwrap().changed.clone();
            let mut told = None;
            let mut frames = 0;
            loop {
                let notification = changed.notified();
                tokio::pin!(notification);
                notification.as_mut().enable();
                self.flush().await;
                if done(self) {
                    return;
                }
                if self.wants_frame() {
                    frames += FRAMES_PER_FLUSH;
                    if frames >= FRAMES_BEFORE_NOTICE {
                        let first = frames < FRAMES_BEFORE_NOTICE + FRAMES_PER_FLUSH;
                        self.tell(waited_at, Some(frames), &mut told, first);
                    }
                    tokio::task::yield_now().await;
                    continue;
                }
                frames = 0;
                self.tell(waited_at, None, &mut told, false);
                notification.await;
            }
        }
    }

    /// Prints what a wait is doing, with the status and the commands recorded so far, when
    /// it switched between drawing and blocking or those changed since `told`, or `always`.
    /// `drawn` is how many frames it has drawn in a row, or `None` when it blocks on the
    /// connection.
    fn tell(
        &self,
        waited_at: &std::panic::Location<'_>,
        drawn: Option<usize>,
        told: &mut Option<(bool, String, Vec<&'static str>, Vec<String>)>,
        always: bool,
    ) {
        let now = (
            drawn.is_none(),
            self.shared.lock().unwrap().status.clone(),
            self.commands.clone(),
            self.sent.clone(),
        );
        if always || told.as_ref() != Some(&now) {
            let doing = match drawn {
                Some(frames) => format!("has drawn {frames} frames in a row"),
                None => "waits on the connection".to_owned(),
            };
            eprintln!(
                "the wait at {waited_at} {doing}; status: {:?}; commands: {:?}; sent: {:?}",
                now.1, now.2, now.3
            );
            *told = Some(now);
        }
    }

    /// The last frame asked for the next one at once, as a running app would draw it. Only
    /// with a short [`FRAME`] does this tell such a frame from a delayed repaint: egui takes
    /// the frame's predicted time off a repaint's delay, and egui_kittest predicts its own
    /// step, a quarter second by default, so every shorter delay would read as zero.
    fn wants_frame(&self) -> bool {
        self.harness
            .output()
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|viewport| viewport.repaint_delay.is_zero())
    }

    async fn click(&mut self, label: &str) {
        self.press(|d| d.harness.get_by_label(label).rect().center())
            .await;
    }

    /// Clicks where `at` finds the target once it holds still. A click queued at a centre
    /// measured in the frame before lands wherever that point is when it is pressed, and a
    /// reply arriving in between may move the layout (a line above appearing or going), so
    /// the pointer rests on the target, re-measured each frame, until it stays put, and is
    /// pressed there; pressing elsewhere than it rests would drag the column instead.
    async fn press(&mut self, at: impl Fn(&Desktop) -> egui::Pos2) {
        let mut pos = at(self);
        for _ in 0..SETTLE_FRAMES {
            self.harness.hover_at(pos);
            self.harness.step();
            let now = at(self);
            if now == pos {
                break;
            }
            pos = now;
        }
        for pressed in [true, false] {
            self.harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            self.harness.step();
        }
        self.flush().await;
    }

    /// Brings the dock tab `name` forward from ⚙ → Panels. The right-hand tab bar is wider
    /// than its column, which clips the tabs at its end: a tab there is not on screen to press.
    async fn open_panel(&mut self, name: &str) {
        self.click("⚙").await;
        self.click("Panels").await;
        // A feature's entry carries its icon before its name; its tab is named "<name> tab".
        self.press(|d| {
            d.harness
                .query_all_by_label_contains(name)
                .find(|node| {
                    node.accesskit_node()
                        .label()
                        .is_some_and(|label| label.ends_with(name))
                })
                .unwrap_or_else(|| panic!("no Panels entry {name}"))
                .rect()
                .center()
        })
        .await;
    }

    /// The row of the Lanes tab titled `label`. Decisions, the dock's right column, may name the
    /// same lane once its attention is read.
    fn lane_row(&self, label: &str) -> Option<egui::Rect> {
        let decisions = self
            .harness
            .query_by_label("Decisions tab")
            .map_or(f32::INFINITY, |tab| tab.rect().left() - 30.0);
        self.harness
            .query_all_by_label(label)
            .map(|node| node.rect())
            .find(|rect| rect.left() < decisions)
    }

    /// Opens the board's fold of detached lanes, whatever it counts, once it is drawn.
    async fn unfold_detached(&mut self) {
        const FOLD: &str = "Detached lanes · ";
        self.until(|d| d.shows_part(FOLD) && d.lane_notices_loaded())
            .await;
        self.press(|d| {
            d.harness
                .query_all_by_label_contains(FOLD)
                .next()
                .expect("the fold of detached lanes")
                .rect()
                .center()
        })
        .await;
    }

    async fn click_lane(&mut self, label: &str) {
        self.drawn(|d| d.lane_row(label).is_some()).await;
        self.press(|d| d.lane_row(label).expect("the lane's row").center())
            .await;
    }

    async fn click_button(&mut self, label: &str) {
        self.press(|d| {
            d.harness
                .get_by_role_and_label(egui::accesskit::Role::Button, label)
                .rect()
                .center()
        })
        .await;
    }

    /// The window the screens are drawn in.
    fn window() -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0))
    }

    /// The centre of the first label that contains one of `parts` and lies in the window: a
    /// point outside every list, where a scroll moves the window itself.
    fn anchor(&self, parts: &[&str]) -> Option<egui::Pos2> {
        parts.iter().find_map(|part| {
            self.harness
                .query_all_by_label_contains(part)
                .map(|node| node.rect().center())
                .find(|center| Self::window().contains(*center))
        })
    }

    /// A button's accessibility bounds include clipped content. Before sending a real
    /// pointer click, check that egui's hit-test rectangle for the button covers its centre.
    fn clickable_center(&self, button: egui_kittest::Node<'_>) -> Option<egui::Pos2> {
        let rect = button.rect();
        let center = rect.center();
        self.harness
            .ctx
            .interactive_rects_last_pass()
            .iter()
            .any(|hit| rect.contains_rect(*hit) && hit.contains(center))
            .then_some(center)
    }

    /// Whether the first label named `label` lies inside `region` and the window.
    fn within(&self, label: &str, region: egui::Rect) -> bool {
        self.harness
            .query_all_by_label(label)
            .next()
            .is_some_and(|node| {
                let center = node.rect().center();
                region.contains(center) && Self::window().contains(center)
            })
    }

    /// Scrolls over `hover` until `done`, as a person scrolls to a control, and lets go
    /// there, so nothing still scrolls under the click that follows.
    ///
    /// The scroll is a touchpad gesture (a start, moves, an end), not wheel notches: egui
    /// spreads a notch over the frames after it, by each frame's length, so at [`FRAME`]
    /// most of a notch would still be pending when `done` first holds and would move the
    /// screen under the next click. A gesture's move is applied whole in the frame it
    /// arrives, and its end leaves nothing pending, so the screen stays where `done` saw it.
    async fn wheel_until(
        &mut self,
        control: &str,
        hover: impl Fn(&Desktop) -> egui::Pos2,
        done: impl Fn(&Desktop) -> bool,
    ) {
        self.wheel_by_until(-120.0, control, hover, done).await;
    }

    /// [`Self::wheel_until`] with each move of the gesture `dy` points (negative scrolls down).
    async fn wheel_by_until(
        &mut self,
        dy: f32,
        control: &str,
        hover: impl Fn(&Desktop) -> egui::Pos2,
        done: impl Fn(&Desktop) -> bool,
    ) {
        let mut touching = false;
        for _ in 0..400 {
            if done(self) {
                if !touching {
                    return;
                }
                self.scroll_event(egui::TouchPhase::End, 0.0);
                touching = false;
                self.flush().await;
                continue;
            }
            self.harness.hover_at(hover(self));
            if !touching {
                self.scroll_event(egui::TouchPhase::Start, 0.0);
                touching = true;
            }
            self.scroll_event(egui::TouchPhase::Move, dy);
            self.flush().await;
            // The scroll offset is applied at the end of a frame. Let the resulting
            // layout and its requests be drawn before deciding to scroll again.
            while !done(self) && self.wants_frame() {
                self.flush().await;
                tokio::task::yield_now().await;
            }
        }
        let at = self
            .harness
            .query_all_by_label(control)
            .map(|node| node.rect())
            .collect::<Vec<_>>();
        panic!(
            "scrolling did not reach the expected state for \"{control}\": \
             bounds: {at:?}, hovering at {:?}",
            hover(self)
        );
    }

    fn scroll_event(&mut self, phase: egui::TouchPhase, dy: f32) {
        self.harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, dy),
            phase,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
    }

    /// Scrolls the window (not a list) back up until the first label named `label` is in view.
    async fn scroll_window_up_to(&mut self, label: &str, anchors: &[&str]) {
        self.wheel_by_until(
            120.0,
            label,
            |d| d.anchor(anchors).unwrap_or(Self::window().center()),
            |d| d.within(label, Self::window()),
        )
        .await;
    }

    /// Scrolls the window (not a list) until the first label named `label` is in view.
    async fn scroll_window_to(&mut self, label: &str, anchors: &[&str]) {
        self.wheel_until(
            label,
            |d| d.anchor(anchors).unwrap_or(Self::window().center()),
            |d| d.within(label, Self::window()),
        )
        .await;
    }

    /// Scroll the inner list to its paging boundary and wait for the requested page,
    /// without sending more wheel input while it is at its end. egui would otherwise
    /// pass that input to the outer column until the reply grows the inner list again.
    async fn scroll_to_next_page(
        &mut self,
        first_row: &str,
        page: Paging,
        page_drawn: impl Fn(&Desktop) -> bool,
    ) -> egui::Pos2 {
        let hover = self
            .harness
            .get_all_by_label(first_row)
            .next()
            .unwrap()
            .rect()
            .center();
        self.page_to_hold = Some(page);
        self.wheel_until(first_row, |_| hover, |d| d.held_page.is_some())
            .await;
        assert!(
            !page_drawn(self),
            "next page rendered before releasing the request"
        );
        self.page_to_hold = None;
        let action = self
            .held_page
            .take()
            .expect("the list asked for the next page");
        self.actions.send(Action::Feature(action)).await.unwrap();
        self.until(page_drawn).await;
        hover
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn clicks_on_runs_and_goals_reach_the_core_and_its_answers_come_back() {
    let world = start().await;
    let child = world
        .boot
        .runtime
        .delegate_background_as_child(
            world.lead,
            runtime::Role::Worker,
            "child task",
            runtime::RunConfig {
                project_root: Some(world._dir.path().canonicalize().unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    world.model.0.notified().await;
    world
        .boot
        .runtime
        .create_thread_goal(
            LEAD,
            world.lead,
            "ship it".into(),
            vec!["tests pass".into()],
        )
        .unwrap();

    // The lead's subagents are the first level, as the Web client lists them.
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    let QueryReply::Execution(ExecutionReply::RunDetails(children)) = world
        .web(
            "web-children",
            Query::Execution(ExecutionQuery::ListRunDetails(RunDetailsQuery {
                thread: ThreadId::new(LEAD).unwrap(),
                scope: RunScope::Children {
                    parent: RunId::new(world.lead.to_string()).unwrap(),
                },
                page: Default::default(),
            })),
        )
        .await
    else {
        panic!("run details expected");
    };
    assert_eq!(children.items.len(), 1);
    assert_eq!(children.items[0].summary.id.as_str(), child.to_string());
    let child_name = children.items[0].name.clone();
    desktop.until(|d| d.shows(&child_name)).await;

    // Goal review: the conversation band's toggle sends the command, the core flips the goal,
    // and the band shows it. The band is drawn by the whole window only;
    // it shares the column's state, so the selection and the goal already read stay.
    let before = world.web_execution("goal-before").await.goal.unwrap();
    assert!(!before.review_enabled);
    assert_ne!(
        before.phase,
        GoalPhase::Complete,
        "a completed goal's toggle is disabled"
    );
    let mut page = Desktop::page(
        world.shared.clone(),
        world.actions.clone(),
        world.project.clone(),
        LEAD,
    );
    page.until(|d| {
        d.shows("Goal: ship it")
            && d.harness
                .query_by_label("Enable independent review before completion")
                .is_some_and(|node| !node.accesskit_node().is_disabled())
    })
    .await;
    page.click("Enable independent review before completion")
        .await;
    page.until(|d| {
        d.sent.iter().any(|command| command == "SetGoalReview")
            && d.shows("Disable independent review before completion")
    })
    .await;
    assert_eq!(
        page.sent
            .iter()
            .filter(|command| command.as_str() == "SetGoalReview")
            .count(),
        1,
        "one click must send exactly one review command"
    );
    let after = world.web_execution("goal-after").await.goal.unwrap();
    assert!(after.review_enabled);

    for run in [child, world.lead] {
        world.boot.runtime.cancel(run).unwrap();
        let _ = world.boot.runtime.wait(run).await;
    }
}

// Given: a lane the runtime started, whose root no host binding names, with that root stopped
//        and a child and a grandchild of it still running
// When: the child's card on the lane thread's Agents tab is stopped and confirmed
// Then: the child stops, no other run does, and the lane thread stays unbound
#[tokio::test(flavor = "multi_thread")]
async fn a_run_under_a_lane_root_the_host_never_bound_is_stopped_from_the_agents_tab_alone() {
    let world = start().await;
    let runtime = &world.boot.runtime;
    let lane = runtime
        .open_lane(world.lead, "e2e-stop-run", brief())
        .unwrap();
    waiting(runtime, lane.root_run_id).await;
    let project_root = world._dir.path().canonicalize().unwrap();
    world
        .boot
        .storage_writer()
        .upsert_threads_host(&[LEAD, lane.thread_id.as_str()].map(|thread| {
            storage::threads::ThreadUpsert {
                thread_id: thread.to_owned(),
                project_id: Some(world.project.as_str().to_owned()),
                project_root: Some(project_root.to_string_lossy().into_owned()),
                ..Default::default()
            }
        }))
        .unwrap();
    world.model.1.send_replace(false);
    let other = start_chat(&world.backend, &world.project, "other");
    reached(runtime, other, AgentRunPhase::Running).await;
    let config = || runtime::RunConfig {
        project_root: Some(project_root.clone()),
        ..Default::default()
    };
    let worker = runtime
        .delegate_background_as_child(lane.root_run_id, runtime::Role::Worker, "child", config())
        .unwrap();
    let grandchild = runtime
        .delegate_background_as_child(worker, runtime::Role::Worker, "grandchild", config())
        .unwrap();
    reached(runtime, worker, AgentRunPhase::Running).await;
    reached(runtime, grandchild, AgentRunPhase::Running).await;
    runtime
        .stop(lane.root_run_id, runtime::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(
        runtime.wait(lane.root_run_id).await.unwrap(),
        AgentRunPhase::Stopped
    );
    assert_eq!(phase_of(&world, worker), AgentRunPhase::Running);
    assert_eq!(phase_of(&world, grandchild), AgentRunPhase::Running);
    cached(&world.shared, &[worker, grandchild, other]).await;
    let bound = || {
        world
            .boot
            .host
            .lock()
            .unwrap()
            .service()
            .bindings
            .root_of(&lane.thread_id)
    };
    // A host that bound the lane root on its own would let this test pass for another reason.
    assert!(bound().is_none());

    let mut desktop = world.desktop();
    desktop.select(&lane.thread_id);
    desktop.until(|d| d.shows("Stop")).await;
    desktop.click("Stop").await;
    desktop.until(|d| d.shows("Confirm?")).await;
    desktop.click("Confirm?").await;
    // A refusal ends the wait too, so it fails below instead of hanging.
    desktop
        .until(|d| {
            d.shows("Stop failed")
                || runtime
                    .inspect_agent(worker)
                    .is_ok_and(|agent| agent.phase == AgentRunPhase::Stopped)
        })
        .await;

    assert!(!desktop.shows("Stop failed"));
    assert_eq!(
        desktop
            .sent
            .iter()
            .filter(|command| command.as_str() == "StopRun")
            .count(),
        1
    );
    assert_eq!(runtime.wait(worker).await.unwrap(), AgentRunPhase::Stopped);
    assert_eq!(phase_of(&world, grandchild), AgentRunPhase::Running);
    assert!(!runtime.graceful_stop_requested(grandchild));
    assert_eq!(phase_of(&world, other), AgentRunPhase::Running);
    assert_eq!(phase_of(&world, lane.root_run_id), AgentRunPhase::Stopped);
    assert!(!matches!(
        phase_of(&world, world.lead),
        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
    ));
    assert!(bound().is_none());

    for run in [grandchild, other, world.lead] {
        let _ = runtime.cancel(run);
    }
}

// Given: a lane whose run waits
// When: the core status is read the way the Update confirmation reads it
// Then: the waiting lane is counted, so the confirmation does not say that nothing is running
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_lane_is_counted_in_the_core_status() {
    use workbench_protocol::namespaces::lifecycle::{LifecycleQuery, LifecycleReply};
    let world = start().await;
    let lane = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-count", brief())
        .unwrap();
    waiting(&world.boot.runtime, lane.root_run_id).await;
    let status = || {
        let ReplyPayload::Query(QueryReply::Lifecycle(LifecycleReply::CoreStatus(status))) =
            request(
                &world.backend,
                "status",
                RequestBody::Query(Query::Lifecycle(LifecycleQuery::GetCoreStatus)),
            )
        else {
            panic!("expected the core status");
        };
        status
    };
    assert_eq!(status().running.waiting_lanes, 1);
    for run in [lane.root_run_id, world.lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lane_operations_on_the_screen_reach_the_ledger_and_survive_a_thread_switch_and_a_reconnect()
 {
    let world = start().await;
    let lane = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-open", brief())
        .unwrap();
    waiting(&world.boot.runtime, lane.root_run_id).await;
    // The workspace puts both threads in the lead's project; the ledger requires that before a
    // detached lane can be attached to its lead again.
    let side = world.boot.storage_writer().clone();
    let project_root = world._dir.path().canonicalize().unwrap();
    side.clone()
        .upsert_threads_host(&[LEAD, lane.thread_id.as_str()].map(|thread| {
            storage::threads::ThreadUpsert {
                thread_id: thread.to_owned(),
                project_id: Some(world.project.as_str().to_owned()),
                project_root: Some(project_root.to_string_lossy().into_owned()),
                ..Default::default()
            }
        }))
        .unwrap();
    let mut desktop = world.desktop();
    desktop.select(LEAD);

    // The lane is shown as the Web client lists it.
    let listed = world.web_lanes("web-lanes", false).await;
    assert_eq!(listed.items.len(), 1);
    assert_eq!(listed.items[0].lane_id.as_str(), lane.lane_id);
    desktop
        .until(|d| d.shows(OBJECTIVE) && d.lane_notices_loaded())
        .await;

    // Detach from the screen: the core's event, not a reload, brings the lane to the
    // detached section and takes it out of the lead's list.
    desktop.click("Detach lane").await;
    desktop.unfold_detached().await;
    desktop
        .until(|d| d.shows(&format!("Detached: {OBJECTIVE}")))
        .await;
    assert!(world.web_lanes("web-managed", false).await.items.is_empty());
    assert_eq!(world.web_lanes("web-detached", true).await.items.len(), 1);

    // Another thread and back, then a new connection: the core still offers it.
    desktop.select("some-other-thread");
    desktop
        .until(|d| !d.shows(&format!("Detached: {OBJECTIVE}")))
        .await;
    desktop.select(LEAD);
    desktop
        .until(|d| d.shows(&format!("Detached: {OBJECTIVE}")))
        .await;
    let mut restarted = world.restarted_desktop().await;
    restarted.select(LEAD);
    restarted.unfold_detached().await;
    restarted
        .until(|d| d.shows(&format!("Detached: {OBJECTIVE}")))
        .await;

    // Reattach from the screen: the lead's current root run is read first, then sent.
    desktop.click("Reattach").await;
    desktop
        .until(|d| d.shows("Detach lane") && !d.shows_part("Detached: "))
        .await;
    assert_eq!(
        world.web_lanes("web-reattached", false).await.items.len(),
        1
    );
    assert!(world.web_lanes("web-none", true).await.items.is_empty());

    // The operator stops the lead: the open lane shows its notices held, and the refusal of a
    // resume while the stop stands comes back to the screen. Continuing frees them.
    desktop.click_lane(OBJECTIVE).await;
    desktop.until(|d| d.shows_part("Questions → ")).await;
    world
        .boot
        .runtime
        .stop(world.lead, runtime::StopScope::SelfOnly)
        .unwrap();
    desktop.until(|d| d.shows_part("Lead stopped")).await;
    desktop.click("Resume notifications").await;
    desktop
        .until(|d| d.shows_part("Resume notifications: ") && d.shows_part("lead_stopped"))
        .await;
    let ReplyPayload::Command(_) = request(
        &world.backend,
        "continue",
        RequestBody::Command(Command::Conversation(ConversationCommand::ContinueChat(
            ContinueChat {
                project: world.project.clone(),
                thread: ThreadId::new(LEAD).unwrap(),
                composer_role: ComposerRole::Orchestrator,
                model_preference: None,
            },
        ))),
    ) else {
        panic!("expected a command reply");
    };
    desktop.until(|d| !d.shows_part("Lead stopped")).await;
    for run in [lane.root_run_id, world.lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}

/// The lane ledger's own record of closes and of the close notices, read straight from the
/// database the core writes.
fn ledger(world: &World, lane_id: &str) -> (Vec<String>, i64) {
    let db = rusqlite::Connection::open_with_flags(
        world
            ._dir
            .path()
            .canonicalize()
            .unwrap()
            .join("evorch-events.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let kinds = db
        .prepare("SELECT kind FROM lane_closes WHERE lane_id=?1 ORDER BY rowid")
        .unwrap()
        .query_map([lane_id], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let notices = db
        .query_row(
            "SELECT COUNT(*) FROM lane_notifications WHERE lane_id=?1 AND event_kind='closed'",
            [lane_id],
            |row| row.get(0),
        )
        .unwrap();
    (kinds, notices)
}

impl World {
    async fn web_close_preview(
        &self,
        id: &str,
        lane: &str,
    ) -> workbench_protocol::namespaces::lanes::LaneClosePreview {
        let QueryReply::Lanes(LanesReply::LaneClosePreview(preview)) = self
            .web(
                id,
                Query::Lanes(LanesQuery::GetLaneClosePreview {
                    lane_id: workbench_protocol::lane_attention::LaneId::new(lane).unwrap(),
                }),
            )
            .await
        else {
            panic!("a close preview was expected");
        };
        *preview
    }
}

impl Desktop {
    async fn type_reason(&mut self, text: &str) {
        let input = self.harness.get_by_role(egui::accesskit::Role::TextInput);
        input.focus();
        self.flush().await;
        self.harness
            .get_by_role(egui::accesskit::Role::TextInput)
            .type_text(text);
        self.flush().await;
    }

    /// The close dialog is open and has read the lane from the core.
    #[track_caller]
    fn until_close_dialog_read<'d>(
        &'d mut self,
        title: &'d str,
    ) -> impl std::future::Future<Output = ()> + 'd {
        self.until(move |d| d.shows(title) && !d.shows_part("Reading the lane from the ledger"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lane_closed_from_the_screen_is_the_ledgers_record_for_every_client_and_a_resend_adds_none()
 {
    use workbench_protocol::commands::CommandResult;
    use workbench_protocol::lane_management::{CloseLane, HumanLaneCloseKind, LaneCloseRecordKind};
    use workbench_protocol::namespaces::{LanesCommand, LanesResult};

    let world = start().await;
    let lane = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-close", brief())
        .unwrap();
    waiting(&world.boot.runtime, lane.root_run_id).await;
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    desktop.until(|d| d.shows(OBJECTIVE)).await;

    // Another client's reading of what the dialog is about to show.
    let seen = world.web_close_preview("web-preview", &lane.lane_id).await;
    assert!(seen.ready.is_none() && seen.current_close.is_none());
    assert_eq!(seen.objective, OBJECTIVE);

    // Cancelling changes nothing.
    desktop.click("Close by human decision…").await;
    desktop
        .until_close_dialog_read("Close lane (unverified)")
        .await;
    assert!(desktop.shows_part("without a result to read"));
    desktop.click("Cancel").await;
    desktop.until(|d| !d.shows("Close lane (unverified)")).await;
    assert_eq!(ledger(&world, &lane.lane_id), (vec![], 0));

    // Close it with a reason.
    desktop.click("Close by human decision…").await;
    desktop
        .until_close_dialog_read("Close lane (unverified)")
        .await;
    desktop.type_reason("checked by hand").await;
    // Closing records the lane in the ledger, but its notice can wake the lead
    // before either client checks that record. Hold the lead's turn at that point.
    let runtime = &world.boot.runtime;
    assert_eq!(
        runtime.inspect_agent(world.lead).unwrap().phase,
        AgentRunPhase::Waiting
    );
    let mut events = runtime.event_bus().subscribe();
    world.model.1.send_replace(false);
    desktop.click("Close lane").await;
    let lead_id = world.lead.to_string();
    desktop
        .until(|d| {
            d.shared
                .lock()
                .unwrap()
                .cache
                .runs
                .get(&lead_id)
                .is_some_and(|run| run.phase == workbench_protocol::views::RunPhase::Running)
        })
        .await;
    desktop
        .until(|d| d.shows_part("Lane ended: ") && d.shows("Lane close: closed (unverified)"))
        .await;
    assert_eq!(
        ledger(&world, &lane.lane_id),
        (vec!["human_closed".to_owned()], 1)
    );
    // Another client sees the same record in the listing and in the preview.
    let listed = world.web_lanes("web-closed", false).await;
    assert_eq!(listed.items.len(), 1);
    let standing = listed.items[0].current_close.clone().expect("a close");
    assert_eq!(standing.kind, LaneCloseRecordKind::HumanClosed);
    let after = world.web_close_preview("web-after", &lane.lane_id).await;
    assert_eq!(after.current_close, Some(standing.clone()));
    // The lane run itself was neither stopped nor woken by the close.
    assert_eq!(
        runtime.inspect_agent(lane.root_run_id).unwrap().phase,
        AgentRunPhase::Waiting
    );
    world.model.1.send_replace(true);
    phase_changed(&mut events, world.lead, AgentRunPhase::Waiting).await;

    // The same request sent again by another client is answered with the record that
    // stands; no record and no notice is added.
    let ReplyPayload::Command(reply) = request(
        &world.backend,
        "resend",
        RequestBody::Command(Command::Lanes(LanesCommand::CloseLane(CloseLane {
            lane_id: workbench_protocol::lane_attention::LaneId::new(&lane.lane_id).unwrap(),
            kind: HumanLaneCloseKind::Complete,
            ready_seq: None,
            expected_management_revision: seen.management_revision,
            expected_request_revision: seen.request_revision,
            note: "checked by hand".into(),
        }))),
    ) else {
        panic!("a command reply was expected");
    };
    let Some(CommandResult::Lanes(LanesResult::Closed(again))) = reply.result.map(|r| *r) else {
        panic!("a close result was expected");
    };
    assert!(again.already_closed);
    assert_eq!(again.close_id, standing.close_id);
    assert_eq!(
        ledger(&world, &lane.lane_id),
        (vec!["human_closed".to_owned()], 1)
    );

    // A window that connects later shows the badge from the ledger.
    let mut restarted = world.restarted_desktop().await;
    restarted.select(LEAD);
    restarted
        .until(|d| d.shows("Lane close: closed (unverified)"))
        .await;
    for run in [lane.root_run_id, world.lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lane_discarded_from_the_screen_is_recorded_as_discarded_and_its_run_keeps_going() {
    let world = start().await;
    let lane = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-discard", brief())
        .unwrap();
    waiting(&world.boot.runtime, lane.root_run_id).await;
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    desktop
        .until(|d| d.shows(OBJECTIVE) && d.lane_notices_loaded())
        .await;
    let before = world
        .boot
        .runtime
        .inspect_agent(lane.root_run_id)
        .unwrap()
        .phase;

    desktop.click("Discard…").await;
    desktop.until_close_dialog_read("Discard lane").await;
    // Discarding claims no completion, so the missing Ready is not warned about.
    assert!(!desktop.shows_part("without a result to read"));
    desktop.type_reason("not needed any more").await;
    desktop.click_button("Discard lane").await;
    desktop
        .until(|d| d.shows_part("Lane ended: ") && d.shows("Lane close: discarded"))
        .await;
    assert_eq!(
        ledger(&world, &lane.lane_id),
        (vec!["discarded".to_owned()], 1)
    );
    let after = world.web_close_preview("web-discard", &lane.lane_id).await;
    assert_eq!(
        after.current_close.map(|close| close.kind),
        Some(workbench_protocol::lane_management::LaneCloseRecordKind::Discarded)
    );
    assert_eq!(
        world
            .boot
            .runtime
            .inspect_agent(lane.root_run_id)
            .unwrap()
            .phase,
        before
    );
    assert_eq!(
        world
            .web_lanes("web-still-managed", false)
            .await
            .items
            .len(),
        1
    );
    for run in [lane.root_run_id, world.lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn another_clients_close_puts_a_badge_on_an_open_window_and_a_new_report_takes_it_off() {
    use workbench_protocol::commands::CommandResult;
    use workbench_protocol::lane_management::{CloseLane, HumanLaneCloseKind};
    use workbench_protocol::namespaces::LanesCommand;

    let world = start().await;
    let lane = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-badge", brief())
        .unwrap();
    waiting(&world.boot.runtime, lane.root_run_id).await;
    // A window of its own (its own connection and subscription), left alone from here on:
    // nothing below reloads it, so only the core's events can change what it shows.
    let mut window = world.restarted_desktop().await;
    window.select(LEAD);
    window.until(|d| d.shows(OBJECTIVE)).await;
    assert!(!window.shows_part("Lane close: "));

    let seen = world.web_close_preview("web-badge", &lane.lane_id).await;
    let ReplyPayload::Command(reply) = request(
        &world.backend,
        "badge-close",
        RequestBody::Command(Command::Lanes(LanesCommand::CloseLane(CloseLane {
            lane_id: workbench_protocol::lane_attention::LaneId::new(&lane.lane_id).unwrap(),
            kind: HumanLaneCloseKind::Discard,
            ready_seq: None,
            expected_management_revision: seen.management_revision,
            expected_request_revision: seen.request_revision,
            note: "from another client".into(),
        }))),
    ) else {
        panic!("a command reply was expected");
    };
    assert!(matches!(
        reply.result.map(|r| *r),
        Some(CommandResult::Lanes(_))
    ));
    window.until(|d| d.shows("Lane close: discarded")).await;

    // The lane reports again, as its run does: the ledger lifts the close and the core
    // announces the report.
    let side = world.boot.storage_writer().clone();
    let appended = side
        .clone()
        .append_lane_report_with_delivery(
            lane.lane_id.clone(),
            seen.management_revision.0,
            event_bus::LaneReportInput {
                status: event_bus::LaneStatus::Working,
                summary: "going again".into(),
                artifact_revision: None,
                failure_episode: None,
                artifact_refs: vec![],
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: event_bus::lane::LaneReportProducer::LaneAgent,
            },
            1,
        )
        .unwrap();
    world.boot.runtime.event_bus().emit(event_bus::Event::new(
        appended
            .lane
            .report_appended_event(&appended.report, Some(lane.root_run_id.to_string())),
    ));
    window.until(|d| !d.shows_part("Lane close: ")).await;
    assert!(
        world
            .web_close_preview("web-lifted", &lane.lane_id)
            .await
            .current_close
            .is_none()
    );
    for run in [lane.root_run_id, world.lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}

/// The saved model input and settings of `runs`, as the database holds them.
fn saved_contexts(world: &World, runs: &[runtime::RunId]) -> Vec<(String, String)> {
    let db = storage::Database::open_read_only(
        &world
            ._dir
            .path()
            .canonicalize()
            .unwrap()
            .join("evorch-events.db"),
    )
    .unwrap();
    runs.iter()
        .map(|run| {
            let record = db.run_context(&run.to_string()).unwrap().unwrap();
            (record.messages_json, record.config_json)
        })
        .collect()
}

/// Cache contract (replaces the embedded window's `lane_delivery_host` attention test): a lane
/// with an unresolved attention item (a Ready report nobody closed, with the lead's notices
/// held) is read by the window, shown on the screen, read again by a second window and by the
/// Web client, and none of it makes the model see anything new or changes the saved model
/// input and settings. Reading does not resolve the item either.
#[tokio::test(flavor = "multi_thread")]
async fn pending_lane_attention_read_and_shown_leaves_the_provider_input_and_saved_prefix_unchanged()
 {
    let world = start().await;
    let lane = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-attention", brief())
        .unwrap();
    waiting(&world.boot.runtime, lane.root_run_id).await;
    let runs = [world.lead, lane.root_run_id];
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    desktop.until(|d| d.shows(OBJECTIVE)).await;
    // The lead is stopped, so a report is held and the roots stay idle (a static fixture: no
    // delivery is scheduled that could add a request of its own).
    desktop.click_lane(OBJECTIVE).await;
    desktop.until(|d| d.shows_part("Questions → ")).await;
    world
        .boot
        .runtime
        .stop(world.lead, runtime::StopScope::SelfOnly)
        .unwrap();
    desktop.until(|d| d.shows_part("Lead stopped")).await;

    // The lane reports Ready and nobody closes it: an unresolved attention item.
    let seen = world
        .web_close_preview("web-attention-seen", &lane.lane_id)
        .await;
    let side = world.boot.storage_writer().clone();
    let appended = side
        .clone()
        .append_lane_report_with_delivery(
            lane.lane_id.clone(),
            seen.management_revision.0,
            event_bus::LaneReportInput {
                status: event_bus::LaneStatus::Ready,
                summary: "unverified artifact".into(),
                artifact_revision: None,
                failure_episode: None,
                artifact_refs: vec![],
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: event_bus::lane::LaneReportProducer::LaneAgent,
            },
            100,
        )
        .unwrap();
    world.boot.runtime.event_bus().emit(event_bus::Event::new(
        appended
            .lane
            .report_appended_event(&appended.report, Some(lane.root_run_id.to_string())),
    ));
    desktop
        .until(|d| d.shows_part("Ready (awaiting close)"))
        .await;
    let attention = |detail: &workbench_protocol::namespaces::lanes::LaneDetail| {
        detail
            .attention
            .iter()
            .map(|item| item.tag)
            .collect::<Vec<_>>()
    };
    let lane_id = workbench_protocol::lane_attention::LaneId::new(&lane.lane_id).unwrap();
    let read = |id: &'static str| {
        let lane_id = lane_id.clone();
        let world = &world;
        async move {
            let QueryReply::Lanes(LanesReply::Lane(detail)) = world
                .web(id, Query::Lanes(LanesQuery::GetLane { lane_id }))
                .await
            else {
                panic!("a lane detail was expected");
            };
            *detail
        }
    };
    let before = read("web-attention-1").await;
    assert!(
        attention(&before)
            .contains(&workbench_protocol::namespaces::lanes::LaneAttentionTag::ReadyUnclosed),
        "the report left an unresolved item: {:?}",
        attention(&before)
    );

    let requests = world.model.2.load(std::sync::atomic::Ordering::SeqCst);
    let saved = saved_contexts(&world, &runs);

    // Reading and drawing it again: another thread and back, a second window that connects
    // now, the Web client.
    desktop.select("some-other-thread");
    desktop
        .until(|d| !d.shows_part("Ready (awaiting close)"))
        .await;
    desktop.select(LEAD);
    desktop.until(|d| d.shows(OBJECTIVE)).await;
    desktop.click_lane(OBJECTIVE).await;
    desktop
        .until(|d| d.shows_part("Ready (awaiting close)"))
        .await;
    let mut second = world.restarted_desktop().await;
    second.select(LEAD);
    second.until(|d| d.shows(OBJECTIVE)).await;
    second.click_lane(OBJECTIVE).await;
    second
        .until(|d| d.shows_part("Ready (awaiting close)"))
        .await;
    let after = read("web-attention-2").await;

    assert_eq!(
        attention(&after),
        attention(&before),
        "reading resolved nothing"
    );
    assert_eq!(
        world.model.2.load(std::sync::atomic::Ordering::SeqCst),
        requests,
        "reading and showing attention makes no model request"
    );
    assert_eq!(
        saved_contexts(&world, &runs),
        saved,
        "the saved model input and settings are not replaced by a read or a redraw"
    );
    for run in runs {
        let _ = world.boot.runtime.cancel(run);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_detached_lane_past_the_first_page_is_shown_and_reattached_from_the_screen() {
    let world = start().await;
    // One more than a default page of detached lanes: the last one is behind the cursor.
    let count = workbench_protocol::limits::DEFAULT_PAGE_SIZE as usize + 1;
    let mut lanes = Vec::new();
    for n in 0..count {
        let lane = world
            .boot
            .runtime
            .open_lane(
                world.lead,
                &format!("bulk-{n}"),
                brief_of(&format!("bulk lane {n}")),
            )
            .unwrap();
        waiting(&world.boot.runtime, lane.root_run_id).await;
        lanes.push(lane);
    }
    let side = world.boot.storage_writer().clone();
    let project_root = world._dir.path().canonicalize().unwrap();
    side.clone()
        .upsert_threads_host(
            &std::iter::once(LEAD.to_owned())
                .chain(lanes.iter().map(|lane| lane.thread_id.clone()))
                .map(|thread| storage::threads::ThreadUpsert {
                    thread_id: thread,
                    project_id: Some(world.project.as_str().to_owned()),
                    project_root: Some(project_root.to_string_lossy().into_owned()),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )
        .unwrap();
    for (n, lane) in lanes.iter().enumerate() {
        let ReplyPayload::Command(_) = request(
            &world.backend,
            &format!("detach-{n}"),
            RequestBody::Command(Command::Lanes(
                workbench_protocol::namespaces::LanesCommand::ManageLane(
                    workbench_protocol::lane_management::ManageLane {
                        request: workbench_protocol::lane_management::LaneManagementRequest {
                            operation_id:
                                workbench_protocol::lane_management::LaneManagementOperationId::new(
                                    format!("e2e-detach-{n}"),
                                )
                                .unwrap(),
                            lane_id: workbench_protocol::lane_attention::LaneId::new(&lane.lane_id)
                                .unwrap(),
                            expected_management_revision: workbench_protocol::wire::Revision(1),
                            action:
                                workbench_protocol::lane_management::LaneManagementAction::Detach,
                        },
                        expected_family_revision: None,
                    },
                ),
            )),
        ) else {
            panic!("expected a command reply");
        };
    }
    // The Web client's second page names the lane behind the cursor.
    let first = world.web_lanes("web-page-1", true).await;
    assert_eq!(first.items.len(), count - 1);
    let QueryReply::Lanes(LanesReply::Lanes(second)) = world
        .web(
            "web-page-2",
            Query::Lanes(LanesQuery::ListLanes(ListLanes {
                lead_thread: ThreadId::new(LEAD).unwrap(),
                policy: None,
                detached: true,
                page: PageRequest {
                    cursor: first.next_cursor.clone(),
                    ..Default::default()
                },
            })),
        )
        .await
    else {
        panic!("lanes expected");
    };
    assert_eq!(second.items.len(), 1);
    let far = second.items[0].clone();

    // The screen shows the first page only; scrolling its list to the end brings the far lane
    // by itself, and the lane's own reattach button attaches exactly that lane to the lead
    // again.
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    let far_label = format!("Detached: {}", far.objective_preview);
    let first_row = format!("Detached: {}", first.items[0].objective_preview);
    desktop.unfold_detached().await;
    desktop.until(|d| d.shows(&first_row)).await;
    assert!(
        !desktop.shows(&far_label),
        "the far lane is behind the cursor"
    );
    // The window is 1024x768 and the screen is used as a person does: the window is scrolled
    // to the list, then the list to the end: the rows it holds are shown, then the far lane is
    // read and drawn last, and its reattach button is clicked likewise.
    desktop.scroll_window_to(&first_row, &["lane"]).await;
    let hover = desktop
        .scroll_to_next_page(&first_row, Paging::DetachedLanes, |d| d.shows(&far_label))
        .await;
    let reattach = |d: &Desktop| {
        d.harness
            .query_all_by_label("Reattach")
            .last()
            .and_then(|button| d.clickable_center(button))
    };
    desktop
        .wheel_until("Reattach", |_| hover, |d| reattach(d).is_some())
        .await;
    assert_eq!(
        desktop
            .harness
            .query_all_by_label_contains("Detached: ")
            .count(),
        count
    );
    desktop
        .press(|d| reattach(d).expect("the far lane's Reattach button is clickable"))
        .await;
    // The lane is a managed one again: the screen says so only after the core's event.
    desktop.until(|d| d.shows(&far.objective_preview)).await;
    let attached = world.web_lanes("web-attached", false).await;
    assert_eq!(
        attached
            .items
            .iter()
            .map(|lane| lane.lane_id.as_str())
            .collect::<Vec<_>>(),
        [far.lane_id.as_str()]
    );
    for lane in &lanes {
        let _ = world.boot.runtime.cancel(lane.root_run_id);
    }
    let _ = world.boot.runtime.cancel(world.lead);
}

/// The pages of `parent`'s child runs as the Web client lists them.
async fn web_children(
    world: &World,
    tag: &str,
    parent: runtime::RunId,
    cursor: Option<PageCursor>,
) -> workbench_protocol::views::Page<workbench_protocol::namespaces::execution::RunDetail> {
    let QueryReply::Execution(ExecutionReply::RunDetails(page)) = world
        .web(
            tag,
            Query::Execution(ExecutionQuery::ListRunDetails(RunDetailsQuery {
                thread: ThreadId::new(LEAD).unwrap(),
                scope: RunScope::Children {
                    parent: RunId::new(parent.to_string()).unwrap(),
                },
                page: PageRequest {
                    cursor,
                    ..Default::default()
                },
            })),
        )
        .await
    else {
        panic!("run details expected");
    };
    page
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_history_past_the_first_page_is_paged_and_drilled_into_with_the_pointer_alone() {
    let world = start().await;
    let count = workbench_protocol::limits::DEFAULT_PAGE_SIZE as usize + 1;
    // The children's turns are held, so all of them stay live runs of the lead for the test.
    world.model.1.send_replace(false);
    let asked_before = world.model.2.load(std::sync::atomic::Ordering::SeqCst);
    let mut kids = std::collections::BTreeMap::new();
    for n in 0..count {
        let kid = world
            .boot
            .runtime
            .delegate_background_as_child(
                world.lead,
                runtime::Role::Worker,
                format!("kid {n}"),
                runtime::RunConfig {
                    project_root: Some(world._dir.path().canonicalize().unwrap()),
                    ..Default::default()
                },
            )
            .unwrap();
        kids.insert(kid.to_string(), kid);
    }
    for kid in kids.values() {
        running(&world.boot.runtime, *kid).await;
    }
    turns_reached(&world.model, asked_before + count).await;
    // The run behind the cursor is the one with a run of its own below it.
    let first = web_children(&world, "web-kids-1", world.lead, None).await;
    assert_eq!(first.items.len(), count - 1);
    assert!(first.next_cursor.is_some());
    let second = web_children(&world, "web-kids-2", world.lead, first.next_cursor).await;
    assert_eq!(second.items.len(), 1);
    let far = second.items[0].clone();
    let grandchild = world
        .boot
        .runtime
        .delegate_background_as_child(
            kids[far.summary.id.as_str()],
            runtime::Role::Worker,
            "grandkid",
            runtime::RunConfig {
                project_root: Some(world._dir.path().canonicalize().unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    running(&world.boot.runtime, grandchild).await;
    turns_reached(&world.model, asked_before + count + 1).await;
    let grandchild_name =
        web_children(&world, "web-grandkids", kids[far.summary.id.as_str()], None)
            .await
            .items[0]
            .name
            .clone();

    // The window is 1024x768 and the screen is used as a person does: every control is
    // scrolled to and clicked with the pointer.
    // The lead's subagents are the tab's first level.
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    let first_row = first.items[0].name.clone();
    desktop.until(|d| d.shows(&first_row)).await;
    // One Open pane per card, drawn for the rows scrolled out of the list too.
    let rows = |d: &Desktop| d.harness.query_all_by_label("Open pane").count();
    let before = rows(&desktop);
    desktop.scroll_window_to(&first_row, &["Subagents"]).await;
    assert_eq!(
        rows(&desktop),
        before,
        "nothing is read before the end is reached"
    );

    // The far run's own drill-down button is the only one, and the run is behind the cursor:
    // scrolling the list to it shows the rows the list holds, and once it ends, the next page
    // arrives by itself, with no button for it.
    let hover = desktop
        .scroll_to_next_page(
            &first_row,
            Paging::Subagents(RunId::new(world.lead.to_string()).unwrap()),
            |d| d.shows("Subagents (1)"),
        )
        .await;
    let drill = |d: &Desktop| {
        d.harness
            .query_by_label("Subagents (1)")
            .and_then(|button| d.clickable_center(button))
    };
    desktop
        .wheel_until("Subagents (1)", |_| hover, |d| drill(d).is_some())
        .await;
    assert!(rows(&desktop) > before);
    desktop
        .press(|d| drill(d).expect("the far run's Subagents button is clickable"))
        .await;
    assert!(
        desktop.shows(far.summary.id.as_str()),
        "the pointer activated the far run's drill-down before waiting for its child page"
    );
    // The grandchild's role label is not unique; the drilled level must hold that one card.
    desktop.until(|d| rows(d) == 1).await;
    assert!(desktop.shows(&grandchild_name));
    // The path leads back to the lead's subagents.
    desktop.scroll_window_up_to("Root", &["Subagents"]).await;
    desktop
        .press(|d| {
            d.clickable_center(d.harness.get_by_label("Root"))
                .expect("the Root button is clickable")
        })
        .await;
    assert!(!desktop.shows("Root"), "the pointer returned to the root");
    desktop.until(|d| d.shows(&first_row)).await;

    for run in kids.values().copied().chain([grandchild, world.lead]) {
        let _ = world.boot.runtime.cancel(run);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_conversation_controls_stay_in_view_beside_a_screenful_of_features() {
    let world = start().await;
    let count = workbench_protocol::limits::DEFAULT_PAGE_SIZE as usize + 1;
    world.model.1.send_replace(false);
    let mut kids = Vec::new();
    for n in 0..count {
        kids.push(
            world
                .boot
                .runtime
                .delegate_background_as_child(
                    world.lead,
                    runtime::Role::Worker,
                    format!("kid {n}"),
                    runtime::RunConfig {
                        project_root: Some(world._dir.path().canonicalize().unwrap()),
                        ..Default::default()
                    },
                )
                .unwrap(),
        );
    }
    world
        .boot
        .runtime
        .create_thread_goal(
            LEAD,
            world.lead,
            "ship it".into(),
            (0..8).map(|n| format!("criterion {n}")).collect(),
        )
        .unwrap();
    // The window opens on every kid running: each gets a subagent pane below the Subagents
    // tab, and the conversation beside them keeps its controls in view.
    cached(&world.shared, &kids).await;
    // The window the client draws: the areas sit in tabs beside the conversation, so a long
    // list in one of them never pushes the conversation's controls out of view.
    let mut desktop = Desktop::page(
        world.shared.clone(),
        world.actions.clone(),
        world.project.clone(),
        LEAD,
    );
    // The goal's criteria are in the conversation's band now: its details list them.
    desktop.until(|d| d.shows("Show goal details")).await;
    desktop.click("Show goal details").await;
    desktop.until(|d| d.shows_part("criterion 7")).await;
    // Folded again, the details leave the conversation's controls where they were.
    desktop.click("Hide goal details").await;
    desktop.open_panel("Shell jobs").await;
    let in_window = |d: &Desktop, control: &str| {
        d.harness
            .query_all_by_label(control)
            .next()
            .is_some_and(|node| Desktop::window().contains(node.rect().center()))
    };
    desktop.until(|d| in_window(d, "Stop")).await;
    assert!(in_window(&desktop, "Message"));
    // With nothing typed, the composer's one button is the Stop.
    desktop
        .harness
        .get_all_by_label("Stop")
        .next()
        .expect("a stop control")
        .click();
    desktop.flush().await;
    desktop.harness.get_by_label("Message").focus();
    desktop
        .harness
        .get_by_label("Message")
        .type_text("one more thing");
    desktop.flush().await;
    assert!(in_window(&desktop, "Queue"));
    desktop.click("Queue").await;
    assert_eq!(desktop.commands, ["stop", "send"]);

    for run in kids.into_iter().chain([world.lead]) {
        let _ = world.boot.runtime.cancel(run);
    }
}

/// A command's name, such as `ResumeLaneDeliveries`, for a wait's report.
fn command_name(command: &Command) -> String {
    let debug = format!("{command:?}");
    debug
        .split(['(', ' ', '{'])
        .nth(1)
        .unwrap_or(&debug)
        .to_owned()
}

const LEARNING_CONFIG: &str = r#"
[providers.local]
type = "anthropic-subscription"
api_protocol = "anthropic-messages"
base_url = "http://127.0.0.1:1/v1"
credential = { type = "keyring", service = "evorch", account = "boundary-e2e-unused" }
models = ["test"]
default_model = "test"
[[routing.routes.worker]]
profile = "local"
[agents.worker.categories.quick]
models = [{route = "worker"}]
[self_improvement]
enabled = true
auto_on_boundaries = true
[tools.browser]
enabled = false
"#;

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_boundary_learning_stage_shows_on_its_own_threads_screen_across_a_reconnect_and_a_failure()
 {
    let world = start_with_config(Some(LEARNING_CONFIG)).await;
    let other = "other";
    let other_root = start_chat(&world.backend, &world.project, other);
    waiting(&world.boot.runtime, other_root).await;

    // The extraction request is held at the model, so the job stays in its stage.
    world.model.1.send_replace(false);
    let requests_before = world.model.2.load(std::sync::atomic::Ordering::SeqCst);
    let handle = world
        .boot
        .runtime
        .request_boundary_learning(runtime::learning_boundary::BoundaryRequest {
            root: world.lead,
            thread_id: LEAD.into(),
            trigger: runtime::learning_boundary::BoundaryTrigger::Close {
                close_id: "close-e2e".into(),
            },
        })
        .unwrap();
    let mut outcome = handle.outcome;
    let admitted = outcome
        .wait_for(|outcome| {
            !matches!(
                outcome,
                runtime::learning_boundary::BoundaryOutcome::Pending
            )
        })
        .await
        .unwrap()
        .clone();
    assert!(
        matches!(
            admitted,
            runtime::learning_boundary::BoundaryOutcome::Admitted { .. }
        ),
        "{admitted:?}"
    );
    turns_reached(&world.model, requests_before + 1).await;

    let source = world.lead.to_string();
    let stage = "Idle · Learning in progress: extracting";
    // The window shows another thread: the mark is on the learning thread's own row.
    let mut desktop = Desktop::page(
        world.shared.clone(),
        world.actions.clone(),
        world.project.clone(),
        other,
    );
    desktop.until(|d| d.shows(stage)).await;
    assert!(!desktop.shows_part("Learning from"));
    // The core names the roots of these chats, so their rows say how they stand.
    assert!(desktop.shows_part("Thread status: Idle"));
    let web = world.web_execution("learning-web").await;
    assert_eq!(web.learning.len(), 1);

    // A window opened after the job started, on the learning thread itself, reads the stored
    // stage.
    let (shared, actions) = connect_gui(world.socket.clone(), world._dir.path()).await;
    let mut reconnected = Desktop::page(shared, actions, world.project.clone(), LEAD);
    reconnected.until(|d| d.shows(stage)).await;
    assert!(!reconnected.shows_part("Learning from"));

    // The held request is answered without reading the source: the job fails. The core is
    // waited for first, then each screen until it holds the failure, so that what follows says
    // what the screen does with a failure and not that it has not arrived.
    let runtime::learning_boundary::BoundaryOutcome::Admitted { task_id } = admitted else {
        unreachable!("admitted above");
    };
    world.model.1.send_replace(true);
    let job_failed = || {
        world
            .boot
            .runtime
            .learning_job_status(&task_id)
            .unwrap()
            .is_some_and(|job| job.state == storage::learning_jobs::LearningJobState::Failed)
    };
    let lead = ThreadId::new(LEAD).unwrap();
    let holds_failure = |d: &Desktop| {
        d.shared
            .lock()
            .unwrap()
            .features
            .execution_mut()
            .is_some_and(|execution| {
                execution.learning_stages(&lead).iter().any(|job| {
                    job.source_run.as_str() == source
                        && job.stage
                            == workbench_protocol::namespaces::execution::LearningStage::Failed
                })
            })
    };
    let ended = |d: &Desktop| !d.shows_part("Learning in progress");
    desktop.until(|d| job_failed() && ended(d)).await;
    reconnected.until(|d| holds_failure(d) && ended(d)).await;
    // Only a Done row says that learning failed; this root waits, so its row is what it was
    // before the job.
    for screen in [&desktop, &reconnected] {
        assert!(screen.shows_part("Thread status: Idle"));
        assert!(!screen.shows("Learning failed or interrupted"));
        assert!(!screen.shows_part("Learning from"));
    }
    assert_eq!(
        world.boot.runtime.inspect_agent(world.lead).unwrap().phase,
        AgentRunPhase::Waiting,
        "the conversation is unaffected"
    );
    for run in [world.lead, other_root] {
        world.boot.runtime.cancel(run).unwrap();
        let _ = world.boot.runtime.wait(run).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn a_boundary_learning_stage_follows_its_job_from_extracting_to_done_without_being_asked() {
    let world = start_with_config(Some(LEARNING_CONFIG)).await;
    let source = world.lead.to_string();
    let script = Arc::new(LearningScript::new(source.clone()));
    *world.model.3.lock().unwrap() = Some(script.clone());

    let handle = world
        .boot
        .runtime
        .request_boundary_learning(runtime::learning_boundary::BoundaryRequest {
            root: world.lead,
            thread_id: LEAD.into(),
            trigger: runtime::learning_boundary::BoundaryTrigger::Close {
                close_id: "close-e2e-stages".into(),
            },
        })
        .unwrap();
    let mut outcome = handle.outcome;
    let task = match outcome
        .wait_for(|outcome| {
            !matches!(
                outcome,
                runtime::learning_boundary::BoundaryOutcome::Pending
            )
        })
        .await
        .unwrap()
        .clone()
    {
        runtime::learning_boundary::BoundaryOutcome::Admitted { task_id } => task_id,
        other => panic!("the close must be admitted, got {other:?}"),
    };

    // The extractor is held: the screen shows the job extracting, and nothing further.
    let stage = |label: &str| format!("Idle · Learning in progress: {label}");
    let mut desktop = Desktop::page(
        world.shared.clone(),
        world.actions.clone(),
        world.project.clone(),
        LEAD,
    );
    desktop.until(|d| d.shows(&stage("extracting"))).await;
    assert!(!desktop.shows_part("reviewing"));

    // Released, the extraction ends and the review begins and is held. The screen is not
    // asked to select or reload anything: it follows what the core announces.
    script.extract_gate.send_replace(true);
    desktop.until(|d| d.shows(&stage("reviewing"))).await;
    assert!(!desktop.shows_part("extracting"));

    // The review is released and the job finishes.
    script.review_gate.send_replace(true);
    let finished = || {
        world
            .boot
            .runtime
            .learning_job_status(&task)
            .unwrap()
            .is_some_and(|job| job.state == storage::learning_jobs::LearningJobState::Finished)
    };
    desktop
        .until(|d| finished() && !d.shows_part("Learning in progress"))
        .await;
    assert!(desktop.shows_part("Thread status: Idle"));
    world.boot.runtime.cancel(world.lead).unwrap();
    let _ = world.boot.runtime.wait(world.lead).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_reminder_series_registers_lists_reads_back_and_cancels_over_the_wire() {
    use workbench_protocol::{commands::CommandResult, conversation::*};
    let w = start().await;
    let thread = ThreadId::new(LEAD).unwrap();
    let schedule = |operation: &str, rule: &str, timezone: Option<&str>, end: ReminderEnd| {
        Command::Conversation(ConversationCommand::ScheduleReminder(ScheduleReminder {
            project: w.project.clone(),
            thread: thread.clone(),
            client_operation_id: operation.into(),
            timing: ReminderTiming::Repeat {
                rule: rule.into(),
                timezone: timezone.map(str::to_owned),
                end,
            },
            body: "check the build".into(),
        }))
    };
    let register = |name: &str, command| {
        let ReplyPayload::Command(saved) = request(&w.backend, name, RequestBody::Command(command))
        else {
            panic!("command reply")
        };
        match saved.result.as_deref() {
            Some(CommandResult::Conversation(ConversationResult::ReminderScheduled {
                id,
                repeat,
                ..
            })) => (id.clone(), repeat.clone()),
            other => panic!("schedule result: {other:?}"),
        }
    };
    let (every, every_repeat) = register(
        "series-every",
        schedule(
            "op-every",
            "every 3h",
            None,
            ReminderEnd::Count { count: 4 },
        ),
    );
    assert_eq!(
        every_repeat,
        Some(ReminderRepeatView::Valid {
            rule: "every 3h".into(),
            timezone: None,
            zone_origin: None,
            end: ReminderEnd::Count { count: 4 },
            occurrence: 1,
        })
    );
    let (weekdays, weekday_repeat) = register(
        "series-weekdays",
        schedule(
            "op-weekdays",
            "0 9 * * 1-5",
            Some("Asia/Tokyo"),
            ReminderEnd::Count { count: 5 },
        ),
    );
    let Some(ReminderRepeatView::Valid {
        rule,
        timezone,
        zone_origin,
        ..
    }) = weekday_repeat
    else {
        panic!("a readable series")
    };
    assert_eq!(
        (rule.as_str(), timezone.as_deref(), zone_origin),
        (
            "Mon-Fri 09:00",
            Some("Asia/Tokyo"),
            Some(ReminderZoneOrigin::Explicit)
        )
    );

    let ReplyPayload::Query(QueryReply::Conversation(ConversationReply::Reminders(active))) =
        request(
            &w.backend,
            "series-list",
            RequestBody::Query(Query::Conversation(ConversationQuery::ListReminders(
                ListReminders {
                    project: w.project.clone(),
                    thread: thread.clone(),
                    status: ReminderListStatus::Active,
                    page: Default::default(),
                },
            ))),
        )
    else {
        panic!("list reply")
    };
    assert_eq!(active.reminders.items.len(), 2);
    assert!(active.reminders.items.iter().all(|item| {
        item.repeat.is_some() && (item.management_id == every || item.management_id == weekdays)
    }));
    assert!(!active.default_zone.name.is_empty());

    let ReplyPayload::Query(QueryReply::Conversation(ConversationReply::ReminderTemplate(
        template,
    ))) = request(
        &w.backend,
        "series-template",
        RequestBody::Query(Query::Conversation(ConversationQuery::GetReminderTemplate(
            GetReminderTemplate {
                project: w.project.clone(),
                thread: thread.clone(),
                id: every.clone(),
            },
        ))),
    )
    else {
        panic!("template reply")
    };
    assert!(template.active);
    assert_eq!(template.creator, ReminderCreator::Human);
    assert_eq!(template.body, "check the build");
    assert_eq!(
        template.timing,
        ReminderTiming::Repeat {
            rule: "every 3h".into(),
            timezone: None,
            end: ReminderEnd::Count { count: 4 },
        }
    );

    let ReplyPayload::Command(cancelled) = request(
        &w.backend,
        "series-cancel",
        RequestBody::Command(Command::Conversation(ConversationCommand::CancelReminder(
            CancelReminder {
                project: w.project.clone(),
                thread: thread.clone(),
                id: every.clone(),
            },
        ))),
    ) else {
        panic!("cancel reply")
    };
    assert!(matches!(
        cancelled.result.as_deref(),
        Some(CommandResult::Conversation(
            ConversationResult::ReminderCancelled {
                state: ReminderState::Cancelled,
                ..
            }
        ))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_reminder_wire_and_desktop_history_deliver_once_across_reconnect() {
    use workbench_protocol::{
        commands::CommandResult, conversation::*, views::MessageRole, wire::UnixMillis,
    };
    let w = start().await;
    let thread = ThreadId::new(LEAD).unwrap();
    let schedule = |body: &str| {
        Command::Conversation(ConversationCommand::ScheduleReminder(ScheduleReminder {
            project: w.project.clone(),
            thread: thread.clone(),
            client_operation_id: "test-schedule".into(),
            // Take the host's clock as the input to a future deadline. Nothing waits for its passage.
            timing: ReminderTiming::Once {
                due_at: UnixMillis(
                    (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as u64)
                        + 86_400_000,
                ),
            },
            body: body.into(),
        }))
    };
    let secret = format!("key {}{}", "AKIA", "IOSFODNN7EXAMPLE");
    let rejected = w.backend.request(
        RequestEnvelope {
            request_id: RequestId::new("reminder-secret").unwrap(),
            session_id: SessionId::new("session").unwrap(),
            body: RequestBody::Command(schedule(&secret)),
        },
        Provenance::human(Surface::Desktop, ClientId::new("client").unwrap()),
    );
    assert!(matches!(rejected.result, ReplyResult::Error(ref error)
        if error.code == workbench_protocol::errors::ErrorCode::InvalidRequest && !error.message.contains(&secret)));
    let ReplyPayload::Command(saved) = request(
        &w.backend,
        "reminder-schedule",
        RequestBody::Command(schedule("keep this for later")),
    ) else {
        panic!("command reply")
    };
    let Some(CommandResult::Conversation(ConversationResult::ReminderScheduled { id, .. })) =
        saved.result.as_deref()
    else {
        panic!("schedule result")
    };
    let list = |status| {
        Query::Conversation(ConversationQuery::ListReminders(ListReminders {
            project: w.project.clone(),
            thread: thread.clone(),
            status,
            page: Default::default(),
        }))
    };
    let ReplyPayload::Query(QueryReply::Conversation(ConversationReply::Reminders(active))) =
        request(
            &w.backend,
            "reminder-list",
            RequestBody::Query(list(ReminderListStatus::Active)),
        )
    else {
        panic!("list reply")
    };
    assert!(active.summary.can_schedule);
    assert_eq!(active.reminders.items.len(), 1);
    assert_eq!(active.reminders.items[0].id, *id);
    request(
        &w.backend,
        "reminder-cancel",
        RequestBody::Command(Command::Conversation(ConversationCommand::CancelReminder(
            CancelReminder {
                project: w.project.clone(),
                thread: thread.clone(),
                id: id.clone(),
            },
        ))),
    );
    let ReplyPayload::Query(QueryReply::Conversation(ConversationReply::Reminders(history))) =
        request(
            &w.backend,
            "reminder-history",
            RequestBody::Query(list(ReminderListStatus::History)),
        )
    else {
        panic!("history reply")
    };
    assert_eq!(history.reminders.items[0].state, ReminderState::Cancelled);

    cached(&w.shared, &[w.lead]).await;
    w.actions
        .send(Action::History(thread.clone(), None, false))
        .await
        .unwrap();
    let changed = w.shared.lock().unwrap().changed.clone();
    loop {
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        if let Some(initial) = &w.shared.lock().unwrap().cache.history.get(LEAD) {
            assert!(initial.iter().all(|row| row.role != MessageRole::Reminder));
            break;
        }
        notification.await;
    }
    let writer = w.boot.storage_writer();
    let due = storage::reminders::REMINDER_MIN_DELAY_NS;
    let scheduled = writer
        .create_reminder(
            storage::reminders::NewReminder {
                project_id: w.project.to_string(),
                thread_id: LEAD.into(),
                creator: storage::reminders::ReminderCreator::Human,
                creation_key: "synthetic-clock".into(),
                time: storage::reminders::ReminderTime::Absolute(due),
                body: "work from the scheduled input".into(),
            },
            0,
            writer.observe_reminder_archive().unwrap(),
        )
        .unwrap();
    // Simulate an already due reservation without sleeping. Accept and wake use the actual host.
    writer.promote_due_reminders_page(due, false).unwrap();
    w.boot.runtime.drive_lane_deliveries(LEAD).await.unwrap();
    async fn received(
        shared: &Arc<Mutex<Shared>>,
        id: &str,
    ) -> workbench_protocol::views::CommittedMessage {
        let changed = shared.lock().unwrap().changed.clone();
        loop {
            let notification = changed.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            let found = shared
                .lock()
                .unwrap()
                .cache
                .history
                .get(LEAD)
                .cloned()
                .unwrap_or_default();
            let mut matching = found
                .into_iter()
                .filter(|m| m.reminder.as_ref().is_some_and(|r| r.id.as_str() == id));
            if let Some(card) = matching.next() {
                assert!(matching.next().is_none());
                return card;
            }
            notification.await;
        }
    }
    let live = received(&w.shared, &scheduled.id).await;
    assert_eq!(live.role, MessageRole::Reminder);
    assert_eq!(live.run.as_str(), w.lead.to_string());
    let (rejoined, actions) = connect_gui(w.socket.clone(), w._dir.path()).await;
    actions
        .send(Action::History(thread, None, false))
        .await
        .unwrap();
    assert_eq!(received(&rejoined, &scheduled.id).await, live);
}

/// The lead's thread with the lead waiting, a child of it and a grandchild of that running (the
/// model holds their turns), and another conversation's run that no Stop of the lead may touch.
struct Tree {
    child: runtime::RunId,
    grandchild: runtime::RunId,
    other: runtime::RunId,
}

/// Until `run` is in `phase`: the phase it holds now, or the event that brings it (the
/// subscription precedes the read, so no transition falls between them).
async fn reached(runtime: &runtime::AgentRuntime, run: runtime::RunId, phase: AgentRunPhase) {
    let mut events = runtime.event_bus().subscribe();
    if runtime
        .inspect_agent(run)
        .is_ok_and(|agent| agent.phase == phase)
    {
        return;
    }
    let id = run.to_string();
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            events.recv().await.unwrap().kind
            && run_id == id
            && to == phase
        {
            return;
        }
    }
}

async fn running_tree(world: &World) -> Tree {
    world.model.1.send_replace(false);
    let other = start_chat(&world.backend, &world.project, "other");
    reached(&world.boot.runtime, other, AgentRunPhase::Running).await;
    let config = || runtime::RunConfig {
        project_root: Some(world._dir.path().canonicalize().unwrap()),
        ..Default::default()
    };
    let child = world
        .boot
        .runtime
        .delegate_background_as_child(world.lead, runtime::Role::Worker, "child", config())
        .unwrap();
    let grandchild = world
        .boot
        .runtime
        .delegate_background_as_child(child, runtime::Role::Worker, "grandchild", config())
        .unwrap();
    reached(&world.boot.runtime, child, AgentRunPhase::Running).await;
    reached(&world.boot.runtime, grandchild, AgentRunPhase::Running).await;
    cached(&world.shared, &[child, grandchild, other]).await;
    Tree {
        child,
        grandchild,
        other,
    }
}

fn phase_of(world: &World, run: runtime::RunId) -> AgentRunPhase {
    world.boot.runtime.inspect_agent(run).unwrap().phase
}

/// The page's Stop (the header's or the composer's), pressed on the screen as it is drawn now.
async fn press_stop(desktop: &mut Desktop, label: &str) {
    desktop.until(|d| d.shows(label)).await;
    desktop
        .harness
        .get_all_by_label(label)
        .next()
        .unwrap_or_else(|| panic!("a {label} control"))
        .click();
    desktop.flush().await;
}

/// The Stop for the subagents of a stopped root: the composer's button is its Continue now, so the
/// Stop for them is the More menu's.
async fn press_stop_agents(desktop: &mut Desktop) {
    desktop.until(|d| d.shows("Continue")).await;
    desktop.click("More").await;
    press_stop(desktop, "Stop agents").await;
}

fn shown_stop(action: &Action) -> &StopChat {
    let Action::Command {
        command: Command::Execution(ExecutionCommand::StopChat(stop)),
        ..
    } = action
    else {
        panic!("a StopChat was expected");
    };
    stop
}

fn status_is(desktop: &Desktop, status: &str) -> bool {
    let state = desktop.shared.lock().unwrap();
    state.connected && state.status == status
}

// Given: the real core with the lead waiting and a child and a grandchild running, and the
//        window showing the lead's Stop
// When: the window's Stop for the lead is pressed and another client stops the lead before it
//       reaches the core, then it is sent
// Then: the core refuses it and stops nothing, the window says so and shows the Stop for the
//       subagents now, nothing is sent again by itself, and that Stop (the person's next
//       press) stops the child and the grandchild but not another conversation's run
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_for_a_root_another_client_stopped_is_refused_and_the_next_press_stops_the_subagents()
 {
    let world = start().await;
    let tree = running_tree(&world).await;
    let mut desktop = Desktop::page(
        world.shared.clone(),
        world.actions.clone(),
        world.project.clone(),
        LEAD,
    );
    press_stop(&mut desktop, "Stop").await;
    let stale = desktop
        .held_stops
        .pop()
        .expect("the window asked for a Stop");
    let shown = shown_stop(&stale);
    assert_eq!(shown.expected_root.as_str(), world.lead.to_string());
    assert_eq!(shown.expected, ObservedStop::RootOnly);

    // Another client stops the root first: its press matches what it showed.
    let ReplyPayload::Command(_) = request(
        &world.backend,
        "other-client-stop",
        RequestBody::Command(Command::Execution(ExecutionCommand::StopChat(
            StopChat::root_only(
                ThreadId::new(LEAD).unwrap(),
                RunId::new(world.lead.to_string()).unwrap(),
            ),
        ))),
    ) else {
        panic!("a command reply was expected");
    };
    assert_eq!(
        world.boot.runtime.wait(world.lead).await.unwrap(),
        AgentRunPhase::Stopped
    );

    // The window's press, made on the root as it was, reaches the core now.
    world.actions.send(stale).await.unwrap();
    let reason = gui::core_client::connection::STOP_TARGET_CHANGED;
    desktop.until(|d| status_is(d, reason)).await;
    // The window reads the session again, so it offers the Stop of what is left.
    desktop.until(|d| d.shows("Continue")).await;
    assert_eq!(desktop.commands, ["stop"], "no Stop is sent by itself");
    assert!(desktop.held_stops.is_empty());
    for run in [tree.child, tree.grandchild, tree.other] {
        assert_eq!(phase_of(&world, run), AgentRunPhase::Running, "{run}");
    }

    // The person presses again, on what is shown now: it matches and takes the subtree.
    desktop.forward_stops = true;
    press_stop_agents(&mut desktop).await;
    for run in [tree.child, tree.grandchild] {
        assert_eq!(
            world.boot.runtime.wait(run).await.unwrap(),
            AgentRunPhase::Stopped
        );
    }
    assert_eq!(phase_of(&world, tree.other), AgentRunPhase::Running);
    let _ = world.boot.runtime.cancel(tree.other);
}

// Given: the real core with the lead waiting and a child and a grandchild running
// When: the window's Stop is pressed, and once the screen shows the Stop for the subagents,
//       that is pressed (both reach the core)
// Then: the first stops the lead alone; the second, built from what the core then held, stops
//       the child and the grandchild and leaves another conversation's run running
#[tokio::test(flavor = "multi_thread")]
async fn the_windows_stop_stops_the_root_and_then_the_subagents_it_then_shows() {
    let world = start().await;
    let tree = running_tree(&world).await;
    let mut desktop = Desktop::page(
        world.shared.clone(),
        world.actions.clone(),
        world.project.clone(),
        LEAD,
    );
    desktop.forward_stops = true;
    press_stop(&mut desktop, "Stop").await;
    assert_eq!(
        world.boot.runtime.wait(world.lead).await.unwrap(),
        AgentRunPhase::Stopped
    );
    desktop.until(|d| d.shows("Continue")).await;
    for run in [tree.child, tree.grandchild, tree.other] {
        assert_eq!(phase_of(&world, run), AgentRunPhase::Running, "{run}");
    }
    press_stop_agents(&mut desktop).await;
    for run in [tree.child, tree.grandchild] {
        assert_eq!(
            world.boot.runtime.wait(run).await.unwrap(),
            AgentRunPhase::Stopped
        );
    }
    assert_eq!(phase_of(&world, tree.other), AgentRunPhase::Running);
    assert_eq!(desktop.commands, ["stop", "stop"]);
    let _ = world.boot.runtime.cancel(tree.other);
}

fn stop_reply(world: &World, id: &str, stop: StopChat) -> ReplyResult {
    world
        .backend
        .request(
            RequestEnvelope {
                request_id: RequestId::new(id).unwrap(),
                session_id: SessionId::new("session").unwrap(),
                body: RequestBody::Command(Command::Execution(ExecutionCommand::StopChat(stop))),
            },
            Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
        )
        .result
}

fn stop_of(root: runtime::RunId, expected: ObservedStop) -> StopChat {
    StopChat {
        thread: ThreadId::new(LEAD).unwrap(),
        expected_root: RunId::new(root.to_string()).unwrap(),
        expected,
    }
}

fn subagents(runs: &[runtime::RunId]) -> ObservedStop {
    ObservedStop::Subagents {
        live_descendants: runs
            .iter()
            .map(|run| RunId::new(run.to_string()).unwrap())
            .collect(),
    }
}

/// The core refused the Stop as a changed target: the typed conflict a client resyncs on.
fn refused(result: ReplyResult) {
    let ReplyResult::Error(error) = result else {
        panic!("the Stop must be refused: {result:?}");
    };
    assert_eq!(error.code, workbench_protocol::errors::ErrorCode::Conflict);
    assert_eq!(
        error.retry,
        workbench_protocol::errors::RetryAdvice::AfterResync
    );
    assert_eq!(
        error.details,
        Some(workbench_protocol::errors::ErrorDetails::StopTargetChanged)
    );
}

// Given: the real core with the lead waiting and a child and a grandchild running
// When: Stops that name a root or a scope other than the core's are sent, before and after the
//       lead is stopped
// Then: each is refused as a changed target and nothing is stopped (the lead's own stale
//       marker included); the one that matches then goes through
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_that_names_a_root_or_scope_the_core_does_not_hold_changes_nothing() {
    let world = start().await;
    let tree = running_tree(&world).await;
    let all = [tree.child, tree.grandchild, tree.other];
    let unchanged = |lead: AgentRunPhase| {
        assert_eq!(phase_of(&world, world.lead), lead);
        for run in all {
            assert_eq!(phase_of(&world, run), AgentRunPhase::Running, "{run}");
        }
    };
    let live = phase_of(&world, world.lead);
    // The root is live, so it is not the subagents-only Stop; and another run is no root of it.
    refused(stop_reply(
        &world,
        "live-root",
        stop_of(world.lead, subagents(&[tree.child, tree.grandchild])),
    ));
    refused(stop_reply(
        &world,
        "other-root",
        stop_of(tree.child, ObservedStop::RootOnly),
    ));
    refused(stop_reply(
        &world,
        "unrelated-root",
        stop_of(tree.other, ObservedStop::RootOnly),
    ));
    unchanged(live);

    let matching = stop_reply(&world, "root", stop_of(world.lead, ObservedStop::RootOnly));
    assert!(matches!(matching, ReplyResult::Success(_)), "{matching:?}");
    assert_eq!(
        world.boot.runtime.wait(world.lead).await.unwrap(),
        AgentRunPhase::Stopped
    );
    // A second root-only Stop is a stale one now; a scope that misses a live descendant, adds
    // one the root does not own, or swaps one for another of the same count is not the core's.
    refused(stop_reply(
        &world,
        "again",
        stop_of(world.lead, ObservedStop::RootOnly),
    ));
    for (id, shown) in [
        ("missing", subagents(&[tree.child])),
        (
            "extra",
            subagents(&[tree.child, tree.grandchild, tree.other]),
        ),
        ("swapped", subagents(&[tree.child, tree.other])),
    ] {
        refused(stop_reply(&world, id, stop_of(world.lead, shown)));
    }
    unchanged(AgentRunPhase::Stopped);

    let malformed = stop_reply(&world, "empty", stop_of(world.lead, subagents(&[])));
    assert!(
        matches!(&malformed, ReplyResult::Error(e) if e.code == workbench_protocol::errors::ErrorCode::InvalidRequest),
        "{malformed:?}"
    );
    let matching = stop_reply(
        &world,
        "subtree",
        stop_of(world.lead, subagents(&[tree.child, tree.grandchild])),
    );
    assert!(matches!(matching, ReplyResult::Success(_)), "{matching:?}");
    for run in [tree.child, tree.grandchild] {
        assert_eq!(
            world.boot.runtime.wait(run).await.unwrap(),
            AgentRunPhase::Stopped
        );
    }
    assert_eq!(phase_of(&world, tree.other), AgentRunPhase::Running);
    let _ = world.boot.runtime.cancel(tree.other);
}

/// The lead's attention as the Web client and as a native connection read it just now: the two
/// are the same page, which is returned.
async fn lead_attention_now(
    world: &World,
    native: &workbench_client::WorkbenchClient,
    id: &str,
) -> workbench_protocol::lane_attention::LeadAttentionPage {
    use workbench_protocol::namespaces::lanes::ListLeadAttention;

    let query = Query::Lanes(LanesQuery::ListLeadAttention(ListLeadAttention {
        lead_thread: ThreadId::new(LEAD).unwrap(),
        after: None,
    }));
    let web = world.web(&format!("web-{id}"), query.clone()).await;
    let native = native.query(query).await.unwrap();
    assert_eq!(
        web, native,
        "{id}: the Web client and the native connection differ"
    );
    let QueryReply::Lanes(LanesReply::LeadAttention(page)) = web else {
        panic!("lead attention expected");
    };
    page.validate().unwrap();
    assert!(page.next_after.is_none() && page.unlisted == 0, "{id}");
    *page
}

/// The one item the lane lists, which must be a pending question.
fn lane_question<'a>(
    page: &'a workbench_protocol::lane_attention::LeadAttentionPage,
    lane: &str,
) -> &'a workbench_protocol::lane_attention::LaneAttentionItem {
    let group = page
        .groups
        .iter()
        .find(|group| group.lane.as_str() == lane)
        .expect("the lane is listed");
    let [item] = group.items.as_slice() else {
        panic!("one item expected: {:?}", group.items);
    };
    item
}

// Given: a Bound host, a lead with a lane whose root asks the lead a question through `ask_user`,
//   and a quiet lane
// When: the lead routes the question to the user through `lane_answer(route_to_user)`, and the
//   Web client answers it
// Then: at each stage a fresh read from the Web client and one from a native connection are the
//   same page: the question is the lead's to decide (answer or hand on), then the user's to answer
//   (inspect only), then gone; the quiet lane is an empty group throughout
#[tokio::test(flavor = "multi_thread")]
async fn the_web_client_and_a_native_connection_read_the_same_attention_through_a_question_to_its_answer()
 {
    use workbench_protocol::lane_attention::{
        LaneAttentionAction, LaneAttentionKind, LaneQuestionResponder,
    };
    use workbench_protocol::namespaces::{QuestionsQuery, QuestionsReply};

    let world = start().await;
    assert_eq!(
        world.boot.runtime.lane_delivery_binding(),
        event_bus::lane::LaneDeliveryBinding::Bound
    );
    let asking = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-asking", brief())
        .unwrap();
    waiting(&world.boot.runtime, asking.root_run_id).await;
    let quiet = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-quiet", brief_of("a quiet lane"))
        .unwrap();
    waiting(&world.boot.runtime, quiet.root_run_id).await;
    let native = workbench_client::WorkbenchClient::connect(
        workbench_client::UnixTransport::connect(&world.socket)
            .await
            .unwrap(),
        workbench_client::ClientConfig::new(
            ClientId::new("native-attention").unwrap(),
            workbench_protocol::handshake::BuildInfo {
                name: "test".into(),
                version: "1".into(),
                revision: None,
            },
        ),
    )
    .await
    .unwrap();

    // Stage 0: the lead's lanes, both quiet, in lane order.
    let mut lanes = [asking.lane_id.clone(), quiet.lane_id.clone()];
    lanes.sort();
    let page = lead_attention_now(&world, &native, "quiet").await;
    let listed: Vec<_> = page
        .groups
        .iter()
        .map(|g| g.lane.as_str().to_owned())
        .collect();
    assert_eq!(listed, lanes);
    assert!(
        page.groups
            .iter()
            .all(|g| g.items.is_empty() && g.unreadable.is_empty())
    );

    // Stage 1: the lane's model asks; the lead's model is held before it acts.
    let script = Arc::new(QuestionScript::new(asking.root_run_id, world.lead));
    *world.model.4.lock().unwrap() = Some(script.clone());
    world
        .boot
        .runtime
        .send_message(asking.root_run_id, "ask the managing lead".into())
        .unwrap();
    script.asked.notified().await;
    let page = lead_attention_now(&world, &native, "asked").await;
    let asked = lane_question(&page, &asking.lane_id);
    let LaneAttentionKind::QuestionPending {
        question: question_id,
        responder: LaneQuestionResponder::Lead { lead_thread },
        ..
    } = &asked.kind
    else {
        panic!("a question for the lead expected: {asked:?}");
    };
    assert_eq!(lead_thread.as_str(), LEAD);
    assert_eq!(
        asked.available_actions,
        [
            LaneAttentionAction::Answer,
            LaneAttentionAction::RouteToUser
        ]
    );
    let question_id = question_id.clone();
    let quiet_group = page
        .groups
        .iter()
        .find(|g| g.lane.as_str() == quiet.lane_id)
        .unwrap();
    assert!(quiet_group.items.is_empty() && quiet_group.unreadable.is_empty());

    // Stage 2: the lead's model lists the question and hands it to the user.
    script.lead_gate.send_replace(true);
    script.routed.notified().await;
    let page = lead_attention_now(&world, &native, "routed").await;
    let routed = lane_question(&page, &asking.lane_id);
    assert!(matches!(
        &routed.kind,
        LaneAttentionKind::QuestionPending {
            question: id,
            responder: LaneQuestionResponder::User,
            ..
        } if *id == question_id
    ));
    assert_eq!(routed.available_actions, [LaneAttentionAction::Inspect]);

    // Stage 3: the user answers on the Web client.
    let QueryReply::Questions(QuestionsReply::Questions(pending)) = world
        .web(
            "web-questions",
            Query::Questions(QuestionsQuery::ListQuestions(
                workbench_protocol::queries::PendingQuery {
                    thread: None,
                    pending_only: true,
                    page: Default::default(),
                },
            )),
        )
        .await
    else {
        panic!("questions expected");
    };
    let [view] = pending.items.as_slice() else {
        panic!("one pending question expected: {:?}", pending.items);
    };
    assert_eq!(view.id.as_str(), question_id.as_str());
    assert!(view.routed_by_lead);
    let reply = world
        .web_command(
            "web-answer",
            workbench_protocol::commands::Command::Questions(
                workbench_protocol::namespaces::QuestionsCommand::AnswerUserQuestionGroup(
                    workbench_protocol::commands::AnswerUserQuestionGroup {
                        thread: view.requester.thread.clone(),
                        group_id: view.group.id.clone(),
                        answers: vec![workbench_protocol::commands::QuestionGroupAnswer {
                            question_id: view.id.clone(),
                            question_revision: view.revision,
                            answer: "the narrow scope".into(),
                        }],
                    },
                ),
            ),
        )
        .await;
    assert!(matches!(reply, ReplyPayload::Command(_)), "{reply:?}");
    let page = lead_attention_now(&world, &native, "answered").await;
    assert!(
        page.groups
            .iter()
            .all(|g| g.items.is_empty() && g.unreadable.is_empty()),
        "an answered question is no longer attention: {page:?}"
    );
}

// E-1. Given: a lead whose notice delivery is stopped, and three Ready notices of its lane,
//             each then damaged in its stored row
// When: the person opens the Lanes tab and the fold of lane notices to check, and the Web and
//       a native client read the listing
// Then: the three records are listed with what was observed of each, and both clients are
//       answered the same page
#[tokio::test(flavor = "multi_thread")]
async fn damaged_lane_notices_are_listed_on_the_lanes_tab_and_read_alike_by_web_and_native() {
    use storage::lane_delivery::{LaneDeliveryOwner, LaneDestinationAction};

    let world = start().await;
    let lane = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-record-issues", brief())
        .unwrap();
    waiting(&world.boot.runtime, lane.root_run_id).await;
    // Stopped before the reports: nothing claims or acknowledges the lead's notices.
    let side = world.boot.storage_writer().clone();
    let destination = side.lane_delivery_destination(LEAD.into()).unwrap();
    side.bind_lane_delivery_destination(
        LEAD.into(),
        destination.as_ref().map_or(0, |bound| bound.epoch),
        destination
            .and_then(|bound| bound.owner)
            .unwrap_or_else(|| LaneDeliveryOwner {
                root_run_id: world.lead.to_string(),
                generation: 1,
            }),
        LaneDestinationAction::Stop,
    )
    .unwrap();
    let seen = world
        .web_close_preview("web-record-issues-seen", &lane.lane_id)
        .await;
    for commit in ["a", "b", "c"] {
        side.clone()
            .append_lane_report_with_delivery(
                lane.lane_id.clone(),
                seen.management_revision.0,
                event_bus::LaneReportInput {
                    status: event_bus::LaneStatus::Ready,
                    summary: format!("artifact {commit}"),
                    artifact_revision: Some(event_bus::lane::ArtifactRevision::CommitSha(
                        commit.repeat(40),
                    )),
                    failure_episode: None,
                    artifact_refs: vec![],
                    needs_human: false,
                    question_refs: vec![],
                    reason_code: None,
                    producer: event_bus::lane::LaneReportProducer::LaneAgent,
                },
                100,
            )
            .unwrap();
    }
    {
        let root = world._dir.path().canonicalize().unwrap();
        let db = rusqlite::Connection::open(root.join("evorch-events.db")).unwrap();
        let notices: Vec<String> = db
            .prepare(
                "SELECT notification_id FROM lane_notifications WHERE lane_id=?1 \
                 AND destination_thread_id=?2 AND event_kind='ready' AND state='pending' \
                 ORDER BY rowid",
            )
            .unwrap()
            .query_map([lane.lane_id.as_str(), LEAD], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(notices.len(), 3, "{notices:?}");
        for (notice, damage) in notices.iter().zip([
            "payload=X'00FF'",
            "payload=CAST(X'FF' AS TEXT)",
            "event_kind='future_kind'",
        ]) {
            let changed = db
                .execute(
                    &format!("UPDATE lane_notifications SET {damage} WHERE notification_id=?1"),
                    [notice],
                )
                .unwrap();
            assert_eq!(changed, 1, "{damage}");
        }
    }

    let mut desktop = Desktop::page(
        world.shared.clone(),
        world.actions.clone(),
        world.project.clone(),
        LEAD,
    );
    desktop.harness.set_size(egui::vec2(1440.0, 1600.0));
    desktop.drawn(|d| d.shows("Lanes board tab")).await;
    desktop.click("Lanes board tab").await;
    const FOLD: &str = "Lane notices to check · 3 shown";
    desktop.until(|d| d.shows(FOLD)).await;
    desktop.click_button(FOLD).await;
    let unreadable = format!(
        "{}: ready — cannot be read by this version; waiting; no receipt marker",
        lane.lane_id
    );
    let unknown = format!(
        "{}: future_kind — of a kind this version does not know; waiting; no receipt marker",
        lane.lane_id
    );
    desktop
        .until(|d| d.count(&unreadable) == 2 && d.count(&unknown) == 1)
        .await;

    let query = Query::Lanes(LanesQuery::ListLaneRecordIssues(
        workbench_protocol::namespaces::lanes::ListLaneRecordIssues {
            thread: ThreadId::new(LEAD).unwrap(),
            page: Default::default(),
        },
    ));
    let web = world.web("web-record-issues", query.clone()).await;
    let native = WorkbenchClient::connect(
        UnixTransport::connect(&world.socket).await.unwrap(),
        gui::core_client::client_config(),
    )
    .await
    .unwrap()
    .query(query)
    .await
    .unwrap();
    assert_eq!(web, native);
    let QueryReply::Lanes(LanesReply::LaneRecordIssues(page)) = web else {
        panic!("the records were expected: {web:?}");
    };
    assert_eq!((page.items.len(), page.next_cursor), (3, None));
}
