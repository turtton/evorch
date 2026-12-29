//! A message typed into a lane's own thread, through the production core: the same wire
//! `SendChat` a client sends, behind `HostBackend` and the real `BootstrappedHost`. The host has
//! never bound the lane's root and the sidebar does not list the thread; the composer asks for a
//! Worker. The message must still reach the lane's own root (same run, Orchestrator, lane
//! scope) so that the lane can report again and its lead can close the new Ready. Only the model
//! is scripted.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use event_bus::{AgentRunPhase, EventKind, EventReceiver, LifecycleEvent};
use evorch_core::backend::HostBackend;
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, Role, RunId, RuntimeError};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::commands::CommandResult;
use workbench_protocol::commands::{Command, ComposerRole, SendChat, ThreadTarget};
use workbench_protocol::envelope::*;
use workbench_protocol::ids::*;
use workbench_protocol::namespaces::execution::invocation::{
    EndInvocation, EndReason, InvocationOwnership, InvocationRole, InvocationStarted,
    StartInvocation,
};
use workbench_protocol::namespaces::workspace::{LineageType, RenameThread, WorkspaceCommand};
use workbench_protocol::namespaces::{
    ConversationCommand, ExecutionCommand, ExecutionResult, WorkspaceQuery, WorkspaceReply,
};
use workbench_protocol::queries::{Query, QueryReply};

#[path = "lane_continuation/agent_input_rows.rs"]
mod agent_input_rows;
#[path = "lane_continuation/agent_input_upgrade.rs"]
mod agent_input_upgrade;
#[path = "lane_continuation/close_archive.rs"]
mod close_archive;
#[path = "lane_continuation/discord_old_state.rs"]
mod discord_old_state;

const LEAD: &str = "lead";
const OBJECTIVE_LINE: &str = "Investigate the flaky   build";
const TITLE: &str = "Investigate the flaky build";
const FOLLOW_UP: &str = "please also check the second target";

struct BlockedTurn {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

/// A run with a scripted tool call makes it once, a run listed in `finishing` ends its turn
/// with `finish`, and every other turn only says it is idle and waits. The prefix of the
/// provider requests is asserted on the production wire in `core_workspace_cache`.
#[derive(Default)]
struct Model {
    scripted: Mutex<HashMap<String, ContentBlock>>,
    finishing: Mutex<std::collections::HashSet<String>>,
    /// The messages each run was sent, in request order.
    requests: Mutex<HashMap<String, Vec<Vec<serde_json::Value>>>>,
    blocked: Mutex<HashMap<String, BlockedTurn>>,
}

#[async_trait::async_trait]
impl AgentModel for Model {
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.requests
            .lock()
            .unwrap()
            .entry(invocation.run_id.clone())
            .or_default()
            .push(
                messages
                    .iter()
                    .map(|message| serde_json::to_value(message).unwrap())
                    .collect(),
            );
        let blocked = self.blocked.lock().unwrap().remove(&invocation.run_id);
        if let Some(blocked) = blocked {
            blocked.entered.send(()).unwrap();
            blocked.release.await.unwrap();
        }
        let scripted = self.scripted.lock().unwrap().remove(&invocation.run_id);
        let finish = self.finishing.lock().unwrap().contains(&invocation.run_id);
        let tool = scripted.or_else(|| {
            finish.then(|| ContentBlock::ToolUse {
                id: format!("finish-{}", messages.len()),
                name: "finish".into(),
                input: serde_json::json!({"result":"complete"}),
            })
        });
        let tool_use = tool.is_some();
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![tool.unwrap_or(ContentBlock::Text {
                    text: "idle".into(),
                })],
            },
            usage: Default::default(),
            finish_reason: if tool_use {
                FinishReason::ToolUse
            } else {
                FinishReason::Stop
            },
        })
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "core-lane-continuation".into()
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

struct Core {
    boot: BootstrappedHost,
    backend: HostBackend,
    model: Arc<Model>,
    events: EventReceiver,
    config_dir: std::path::PathBuf,
    _dir: test_socket_dir::SplitDir,
}

impl Core {
    /// A core without a temporary file grace: these tests pin the cleanup
    /// fences and races themselves, which a grace would only postpone.
    async fn open() -> Self {
        Self::open_with_grace(0, None).await
    }

    async fn open_with_grace(
        grace_days: u32,
        clock: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    ) -> Self {
        // Owner hosts bind a unix socket below the ownership root, so the path stays short.
        Self::boot_in(test_socket_dir::SplitDir::new(), grace_days, clock).await
    }

    /// A core over `dir`, which may hold what an earlier core left.
    async fn boot_in(
        dir: test_socket_dir::SplitDir,
        grace_days: u32,
        clock: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    ) -> Self {
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(
            root.join("config.toml"),
            format!(
                "[storage.thread_retention]\narchived_temp_file_delete_after_days = {grace_days}\n"
            ),
        )
        .unwrap();
        let model = Arc::new(Model::default());
        let options = BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: dir.sockets().to_path_buf(),
        };
        let seams = TestSeams {
            model: model.clone(),
            sandbox: Arc::new(Unisolated),
        };
        let boot = match clock {
            Some(clock) => {
                BootstrappedHost::open_with_archive_clock_for_test(options, seams, clock).await
            }
            None => BootstrappedHost::open_with_test_seams(options, seams).await,
        }
        .unwrap();
        let backend = HostBackend::new(boot.host.clone(), "core-lane-continuation".into());
        let events = boot.runtime.event_bus().subscribe();
        Self {
            boot,
            backend,
            model,
            events,
            config_dir: root,
            _dir: dir,
        }
    }

    /// Stops this core and hands back its directory, with everything it saved.
    async fn stop(mut self) -> test_socket_dir::SplitDir {
        self.boot.shutdown().await.unwrap();
        let Self {
            boot,
            backend,
            events,
            _dir,
            ..
        } = self;
        drop((events, backend, boot));
        _dir
    }

    fn request(&self, id: &str, body: RequestBody) -> ReplyPayload {
        let reply = self.backend.request(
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

    /// [`Self::send`], but the core's refusal is returned instead of failing the test.
    fn try_send(
        &self,
        id: &str,
        thread: &str,
        role: ComposerRole,
        text: &str,
    ) -> Result<RunId, String> {
        let ReplyPayload::Query(QueryReply::Workspace(WorkspaceReply::Projects(projects))) = self
            .request(
                &format!("projects-{id}"),
                RequestBody::Query(Query::Workspace(WorkspaceQuery::ListProjects(
                    Default::default(),
                ))),
            )
        else {
            panic!("expected the project list");
        };
        let reply = self.backend.request(
            RequestEnvelope {
                request_id: RequestId::new(id).unwrap(),
                session_id: SessionId::new("session").unwrap(),
                body: RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(
                    SendChat {
                        project: projects.items[0].id.clone(),
                        thread: ThreadId::new(thread).unwrap(),
                        submission_id: SubmissionId::new(format!("sub-{id}")).unwrap(),
                        composer_role: role,
                        text: text.into(),
                        skills: Vec::new(),
                        attachments: Vec::new(),
                        model_preference: None,
                        fork_seed: None,
                        thread_review: None,
                    },
                ))),
            },
            Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
        );
        match reply.result {
            ReplyResult::Success(ReplyPayload::Command(reply)) => reply
                .run_id
                .and_then(|run| run.as_str().parse().ok())
                .ok_or_else(|| "no run".to_owned()),
            ReplyResult::Success(_) => Err("not a command reply".to_owned()),
            ReplyResult::Error(error) => Err(error.message),
        }
    }

    /// What a client sends for one message: the project is the one the core lists.
    fn send(&self, id: &str, thread: &str, role: ComposerRole, text: &str) -> RunId {
        let ReplyPayload::Query(QueryReply::Workspace(WorkspaceReply::Projects(projects))) = self
            .request(
                &format!("projects-{id}"),
                RequestBody::Query(Query::Workspace(WorkspaceQuery::ListProjects(
                    Default::default(),
                ))),
            )
        else {
            panic!("expected the project list");
        };
        let ReplyPayload::Command(reply) = self.request(
            id,
            RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(
                SendChat {
                    project: projects.items[0].id.clone(),
                    thread: ThreadId::new(thread).unwrap(),
                    submission_id: SubmissionId::new(format!("sub-{id}")).unwrap(),
                    composer_role: role,
                    text: text.into(),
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

    fn rename(&self, thread: &str, title: &str) {
        let ReplyPayload::Query(QueryReply::Workspace(WorkspaceReply::ThreadDetail(detail))) = self
            .request(
                "thread-detail",
                RequestBody::Query(Query::Workspace(WorkspaceQuery::GetThreadDetail(
                    ThreadTarget {
                        thread: ThreadId::new(thread).unwrap(),
                    },
                ))),
            )
        else {
            panic!("expected a thread detail");
        };
        self.request(
            "rename",
            RequestBody::Command(Command::Workspace(WorkspaceCommand::RenameThread(
                RenameThread {
                    thread: ThreadId::new(thread).unwrap(),
                    title: title.into(),
                    expected_revision: detail.revision,
                },
            ))),
        );
    }

    /// What `evorch run --thread <thread> --role <role> <prompt>` sends.
    fn start_invocation(
        &self,
        id: &str,
        thread: &str,
        role: InvocationRole,
        prompt: &str,
    ) -> InvocationStarted {
        let ReplyPayload::Command(reply) = self.request(
            id,
            RequestBody::Command(Command::Execution(ExecutionCommand::StartInvocation(
                StartInvocation {
                    invocation: InvocationId::new(id).unwrap(),
                    project_root: self.config_dir.to_string_lossy().into_owned(),
                    role,
                    prompt: prompt.into(),
                    thread: Some(ThreadId::new(thread).unwrap()),
                },
            ))),
        ) else {
            panic!("expected a command reply");
        };
        match reply.result.map(|result| *result) {
            Some(CommandResult::Execution(ExecutionResult::InvocationStarted(started))) => started,
            other => panic!("not an invocation start: {other:?}"),
        }
    }

    fn end_invocation(&self, id: &str) {
        self.request(
            &format!("end-{id}"),
            RequestBody::Command(Command::Execution(ExecutionCommand::EndInvocation(
                EndInvocation {
                    invocation: InvocationId::new(id).unwrap(),
                    reason: EndReason::Interrupted,
                },
            ))),
        );
    }

    /// Receives events until every run in `runs` has reached `wanted`, in any order.
    async fn phase(&mut self, runs: &[RunId], wanted: AgentRunPhase) {
        let mut pending: std::collections::HashSet<String> =
            runs.iter().map(ToString::to_string).collect();
        while !pending.is_empty() {
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) = self.events.recv().await.unwrap().kind
                && pending.contains(&run_id)
            {
                assert_ne!(to, AgentRunPhase::Error, "{run_id} failed: {reason:?}");
                if to == wanted {
                    pending.remove(&run_id);
                }
            }
        }
    }

    /// The lane root makes the scripted call once it is sent `prompt`.
    fn script(&self, run: RunId, call: ContentBlock, prompt: &str) {
        self.model
            .scripted
            .lock()
            .unwrap()
            .insert(run.to_string(), call);
        self.boot.runtime.send_message(run, prompt.into()).unwrap();
    }

    fn report_ready(&self, root: RunId, summary: &str) {
        self.script(
            root,
            ContentBlock::ToolUse {
                id: format!("report-{summary}"),
                name: "lane_report".into(),
                input: serde_json::json!({"status":"ready","summary":summary,"artifact_refs":[{"kind":"path","path":"artifact:one"}]}),
            },
            "report your result",
        );
    }

    /// The runs that were sent a request containing `needle`.
    fn runs_that_saw(&self, needle: &str) -> Vec<String> {
        self.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, requests)| {
                requests.iter().any(|request| {
                    request
                        .iter()
                        .any(|message| message.to_string().contains(needle))
                })
            })
            .map(|(run, _)| run.clone())
            .collect()
    }

    fn stored_title(&self, thread: &str) -> Option<String> {
        self.boot
            .runtime
            .with_storage_reader(|db| db.thread(thread))
            .unwrap()
            .flatten()
            .and_then(|row| row.title)
    }

    /// The title and role the shared sidebar lists the thread with, if it lists it.
    fn sidebar_entry(&self, thread: &str) -> Option<serde_json::Value> {
        let sidebar: serde_json::Value =
            serde_json::from_slice(&std::fs::read(self.config_dir.join("sidebar.json")).ok()?)
                .ok()?;
        sidebar["threads"]
            .as_array()?
            .iter()
            .find(|entry| entry["id"] == thread)
            .cloned()
    }

    fn ledger_root(&self, lane_id: &str) -> String {
        self.boot
            .runtime
            .with_storage_reader(|db| db.lane(lane_id))
            .unwrap()
            .flatten()
            .and_then(|lane| lane.root_run_id)
            .expect("a started lane has a root")
    }
}

// Exercise the real branch ingress and runtime seed path: a lane attachment in the
// sidebar is not a Waiting receipt's DB ancestry, and a runtime fork keeps lane scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lane_and_its_runtime_history_fork_are_not_retained_waiting_roots() {
    use workbench_protocol::{ErrorCode, commands::ForkSeed, wire::MessageCount};
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let rt = core.boot.runtime.clone();
    let lane = rt.open_lane(lead, "fixture-lane", brief()).unwrap();
    let root = lane.root_run_id;
    core.phase(&[root], AgentRunPhase::Waiting).await;
    let (project, count) = rt
        .with_storage_reader(|db| {
            let lead = db.thread(LEAD)?.unwrap();
            let row = db.thread(&lane.thread_id)?.unwrap();
            assert_eq!(row.parent_thread_id, None);
            let record = db.run_context(&root.to_string())?.unwrap();
            let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
            let count = messages
                .iter()
                .filter(|m| m.role != providers::Role::System)
                .count() as u64;
            assert!(count > 0);
            Ok((ProjectId::new(lead.project_id.unwrap()).unwrap(), count))
        })
        .unwrap()
        .unwrap();
    for id in ["fork", "rewind"] {
        let reply = core.backend.request(
            RequestEnvelope {
                request_id: RequestId::new(id).unwrap(),
                session_id: SessionId::new("session").unwrap(),
                body: RequestBody::Command(Command::Conversation(
                    ConversationCommand::BranchThread {
                        project: project.clone(),
                        thread: ThreadId::new(id).unwrap(),
                        fork_seed: ForkSeed {
                            source_run_id: workbench_protocol::ids::RunId::new(root.to_string())
                                .unwrap(),
                            context_len: MessageCount(count),
                        },
                    },
                )),
            },
            Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
        );
        let ReplyResult::Error(error) = reply.result else {
            panic!("branch accepted: {id}");
        };
        assert_eq!(error.code, ErrorCode::InvalidRequest);
    }
    let fork = rt
        .delegate_chat_seeded(
            "runtime-fork",
            runtime::Role::Orchestrator,
            "continue at the prior boundary".into(),
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                project_root: Some(core.config_dir.clone()),
                ..Default::default()
            },
            Some(runtime::ChatForkSeed {
                source_run_id: root.to_string(),
                context_len: count,
            }),
        )
        .unwrap();
    core.phase(&[fork], AgentRunPhase::Waiting).await;
    for run in [root, fork] {
        let members = rt.restart_recipe_inventory().unwrap();
        let member = members.iter().find(|member| member.run == run).unwrap();
        assert_eq!(member.root, run);
        assert!(
            member.lane,
            "lane recipes cannot produce a retained Waiting receipt"
        );
    }
    rt.with_storage_reader(|db| {
        let row = db.thread("runtime-fork")?.unwrap();
        assert_eq!(
            row.parent_thread_id.as_deref(),
            Some(lane.thread_id.as_str())
        );
        assert_eq!(
            db.waiting_thread_identity("runtime-fork", &fork.to_string())?,
            None
        );
        Ok(())
    })
    .unwrap()
    .unwrap();

    let source = core.send(
        "handoff-source",
        "handoff-source",
        ComposerRole::Worker,
        "coordinate a handoff",
    );
    core.phase(&[source], AgentRunPhase::Waiting).await;
    core.script(source, ContentBlock::ToolUse {
        id: "handoff-fixture".into(),
        name: "handoff_to_lane".into(),
        input: serde_json::json!({"original_request":"coordinate a handoff","escalation_reason":"needs orchestration"}),
    }, "handoff now");
    core.phase(&[source], AgentRunPhase::Done).await;
    let handoff = core
        .boot
        .storage_writer()
        .handoff_for_source(source.to_string())
        .unwrap()
        .unwrap();
    let target: RunId = handoff.target_run_id.parse().unwrap();
    core.phase(&[target], AgentRunPhase::Waiting).await;
    let members = rt.restart_recipe_inventory().unwrap();
    assert!(
        members
            .iter()
            .any(|m| m.root == target && m.run == target && m.lane)
    );
    rt.with_storage_reader(|db| {
        let lane = db.lane(&handoff.lane_id)?.unwrap();
        assert!(lane.lead_thread_id.is_none());
        let row = db.thread(&lane.thread_id)?.unwrap();
        assert_eq!(row.escalation_source_run_id, Some(source.to_string()));
        assert!(row.parent_thread_id.is_none());
        assert_eq!(
            db.waiting_thread_identity(&lane.thread_id, &target.to_string())?,
            None
        );
        Ok(())
    })
    .unwrap()
    .unwrap();
    // The client is shown the handoff's lane under its source thread although no record
    // names that parent; a `lane_open` lane stays under its lead alone.
    let summary = |core: &mut Core, id: &str, thread: &str| {
        let ReplyPayload::Query(QueryReply::Workspace(WorkspaceReply::Thread(view))) = core
            .request(
                id,
                RequestBody::Query(Query::Workspace(WorkspaceQuery::GetThread(ThreadTarget {
                    thread: ThreadId::new(thread).unwrap(),
                }))),
            )
        else {
            panic!("expected {thread}");
        };
        view.summary
    };
    let shown = summary(
        &mut core,
        "handoff-lane",
        &event_bus::escalation_thread_id(&handoff.target_run_id),
    );
    assert!(shown.lane && shown.lead_thread.is_none());
    let tree = shown.tree.unwrap();
    assert_eq!(
        tree.parent_thread,
        Some(ThreadId::new("handoff-source").unwrap())
    );
    assert_eq!(tree.lineage, Some(LineageType::Escalation));
    let opened = summary(&mut core, "opened-lane", &lane.thread_id);
    assert!(opened.lead_thread.is_some());
    assert_eq!(opened.tree.unwrap().parent_thread, None);
    core.boot.shutdown().await.unwrap();
}

fn brief() -> event_bus::LaneBrief {
    event_bus::LaneBrief {
        verification_requirements: Default::default(),
        objective: format!("{OBJECTIVE_LINE}\nsecond line that is not part of the title"),
        inputs: vec![],
        deliverables: vec!["artifact".into()],
        acceptance_criteria: vec!["review".into()],
        constraints: vec![],
        workspace: Default::default(),
        report_policy: event_bus::LanePolicy::Attached,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_lane_lists_artifacts_before_the_sidebar_adopts_it() {
    use runtime::artifacts::{CaptureRequest, store_with_refs};
    use workbench_protocol::namespaces::artifacts::{ArtifactsQuery, ArtifactsReply};

    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "artifact-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    let thread = ThreadId::new(&lane.thread_id).unwrap();

    let source = core.config_dir.join("preview.html");
    std::fs::write(&source, "<h1>Lane artifact</h1>").unwrap();
    let record = store_with_refs(
        core.config_dir.join("artifacts"),
        core.boot.storage_writer().clone(),
    )
    .unwrap()
    .capture(
        &core.config_dir,
        None,
        &source,
        CaptureRequest {
            title: "Lane artifact",
            caption: None,
            run_id: lane.root_run_id.to_string(),
            root_run_id: lane.root_run_id.to_string(),
            thread_id: Some(lane.thread_id.clone()),
        },
    )
    .unwrap();

    // The client can select the lane from the projection before any request
    // (such as GetThreadDetail) causes the sidebar to adopt the lane.
    let ReplyPayload::Query(QueryReply::Workspace(WorkspaceReply::Thread(view))) = core.request(
        "projected-lane",
        RequestBody::Query(Query::Workspace(WorkspaceQuery::GetThread(ThreadTarget {
            thread: thread.clone(),
        }))),
    ) else {
        panic!("expected the projected lane");
    };
    assert!(view.summary.lane);
    assert!(core.sidebar_entry(&lane.thread_id).is_none());
    let project = view.summary.project;
    let ReplyPayload::Query(QueryReply::Artifacts(ArtifactsReply::List {
        artifacts, next, ..
    })) = core.request(
        "lane-artifacts",
        RequestBody::Query(Query::Artifacts(ArtifactsQuery::List {
            project: project.clone(),
            thread: thread.clone(),
            after: None,
            limit: 10,
        })),
    )
    else {
        panic!("expected the lane artifact list");
    };
    let [artifact] = &artifacts[..] else {
        panic!("expected exactly one captured artifact");
    };
    assert!(next.is_none());
    assert_eq!(artifact.reference.project, project);
    assert_eq!(artifact.reference.thread, thread);
    assert_eq!(artifact.reference.artifact_id, record.artifact_id);
    assert_eq!(artifact.reference.digest, record.sha256);
    core.boot.shutdown().await.unwrap();
}

fn close_request(
    lane_id: &str,
    ready_seq: u64,
    management: u64,
    request: u64,
) -> runtime::lane_close::LaneCloseRequest {
    runtime::lane_close::LaneCloseRequest {
        lane_id: lane_id.into(),
        ready_seq,
        expected_management_revision: management,
        expected_request_revision: request,
        note: "accepted".into(),
        verification_id: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_message_to_an_unbound_lane_continues_its_root_so_it_can_report_and_be_closed() {
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "continued-lane", brief())
        .unwrap();
    let root = lane.root_run_id;
    core.phase(&[root], AgentRunPhase::Waiting).await;
    assert_eq!(
        core.stored_title(&lane.thread_id).as_deref(),
        Some(TITLE),
        "the lane is titled from its objective when it is created"
    );
    assert!(
        core.sidebar_entry(&lane.thread_id).is_none(),
        "the premise: no client has listed the lane's thread"
    );

    // The lane's first Ready, and the lead's view of it before anything is typed into the lane.
    core.report_ready(root, "first result");
    core.phase(&[root], AgentRunPhase::Waiting).await;
    let writer = core.boot.storage_writer().clone();
    let before = writer.lane_close_context(lane.lane_id.clone()).unwrap();
    let first_ready = before.latest_ready_seq.expect("the lane reported Ready");

    // The same wire message a client sends; the composer asks for a Worker.
    let accepted = core.send(
        "follow-up",
        &lane.thread_id,
        ComposerRole::Worker,
        FOLLOW_UP,
    );
    assert_eq!(accepted, root, "the message continues the lane's own run");
    core.phase(&[root], AgentRunPhase::Waiting).await;
    assert_eq!(
        core.runs_that_saw(FOLLOW_UP),
        vec![root.to_string()],
        "no other run was started for the message"
    );
    assert_eq!(core.ledger_root(&lane.lane_id), root.to_string());
    assert_eq!(core.stored_title(&lane.thread_id).as_deref(), Some(TITLE));
    let listed = core
        .sidebar_entry(&lane.thread_id)
        .expect("the thread is listed once it is used");
    assert_eq!(
        listed["title"], TITLE,
        "the sidebar title is the lane's, not the message"
    );

    // Input ends the earlier Ready's standing: the same close is refused as it always was.
    let refused = core
        .boot
        .runtime
        .close_lane(
            lead,
            close_request(
                &lane.lane_id,
                first_ready,
                before.management_revision,
                before.request_revision,
            ),
        )
        .unwrap_err();
    assert!(
        refused.code.starts_with("stale_"),
        "a close of the Ready that the input superseded was accepted or failed oddly: {refused}"
    );

    // The same root, still the ledger's current root, reports again and the lead closes that.
    core.report_ready(root, "second result");
    core.phase(&[root], AgentRunPhase::Waiting).await;
    let now = writer.lane_close_context(lane.lane_id.clone()).unwrap();
    let second_ready = now.latest_ready_seq.expect("the lane reported Ready again");
    assert!(second_ready > first_ready);
    let closed = core
        .boot
        .runtime
        .close_lane(
            lead,
            close_request(
                &lane.lane_id,
                second_ready,
                now.management_revision,
                now.request_revision,
            ),
        )
        .unwrap();
    assert_eq!(closed.lane_id, lane.lane_id);
    core.boot.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cli_invocation_aimed_at_a_lane_thread_is_input_to_its_root_whatever_the_role() {
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "invoked-lane", brief())
        .unwrap();
    let root = lane.root_run_id;
    core.phase(&[root], AgentRunPhase::Waiting).await;
    let _connection = core
        .boot
        .host
        .lock()
        .unwrap()
        .connections()
        .open(ClientId::new("client").unwrap());

    for (name, role) in [
        ("inv-orchestrator", InvocationRole::Orchestrator),
        ("inv-worker", InvocationRole::Worker),
    ] {
        let prompt = format!("input from {name}");
        let started = core.start_invocation(name, &lane.thread_id, role, &prompt);
        assert_eq!(started.run.as_str(), root.to_string());
        assert_eq!(started.ownership, InvocationOwnership::InputOnly);
        core.phase(&[root], AgentRunPhase::Waiting).await;
        assert_eq!(core.runs_that_saw(&prompt), vec![root.to_string()]);
        assert_eq!(core.ledger_root(&lane.lane_id), root.to_string());
        core.end_invocation(name);
    }
    assert_eq!(core.stored_title(&lane.thread_id).as_deref(), Some(TITLE));
    assert_eq!(
        core.boot.runtime.inspect_agent(root).unwrap().phase,
        AgentRunPhase::Waiting,
        "ending an input-only invocation leaves the lane's run alone"
    );

    // The root that took the input is still the one that reports and is closed.
    core.report_ready(root, "result after the invocations");
    core.phase(&[root], AgentRunPhase::Waiting).await;
    let now = core
        .boot
        .storage_writer()
        .lane_close_context(lane.lane_id.clone())
        .unwrap();
    core.boot
        .runtime
        .close_lane(
            lead,
            close_request(
                &lane.lane_id,
                now.latest_ready_seq.expect("the lane reported Ready"),
                now.management_revision,
                now.request_revision,
            ),
        )
        .unwrap();
    core.boot.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_finished_lane_restores_its_own_root_and_a_rename_survives_the_next_message()
{
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "finished-lane", brief())
        .unwrap();
    let root = lane.root_run_id;
    core.phase(&[root], AgentRunPhase::Waiting).await;

    // The lane ends its own turn for good: nothing is live, nothing is bound by the host.
    core.model
        .finishing
        .lock()
        .unwrap()
        .insert(root.to_string());
    core.boot
        .runtime
        .send_message(root, "wrap up".into())
        .unwrap();
    core.boot.runtime.wait(root).await.unwrap();
    core.model
        .finishing
        .lock()
        .unwrap()
        .remove(&root.to_string());
    assert_eq!(
        core.boot.runtime.inspect_agent(root).unwrap().phase,
        AgentRunPhase::Done
    );

    let first = core.send(
        "after-done",
        &lane.thread_id,
        ComposerRole::Worker,
        FOLLOW_UP,
    );
    assert_eq!(first, root, "the finished root is restored, not replaced");
    core.phase(&[root], AgentRunPhase::Waiting).await;
    core.rename(&lane.thread_id, "Renamed by the user");
    let second = core.send(
        "after-rename",
        &lane.thread_id,
        ComposerRole::Orchestrator,
        "one more thing",
    );
    assert_eq!(second, root);
    core.phase(&[root], AgentRunPhase::Waiting).await;
    assert_eq!(core.ledger_root(&lane.lane_id), root.to_string());
    assert_eq!(
        core.stored_title(&lane.thread_id).as_deref(),
        Some("Renamed by the user")
    );
    assert_eq!(
        core.sidebar_entry(&lane.thread_id).unwrap()["title"],
        "Renamed by the user"
    );

    core.report_ready(root, "result after a restore");
    core.phase(&[root], AgentRunPhase::Waiting).await;
    let now = core
        .boot
        .storage_writer()
        .lane_close_context(lane.lane_id.clone())
        .unwrap();
    core.boot
        .runtime
        .close_lane(
            lead,
            close_request(
                &lane.lane_id,
                now.latest_ready_seq.expect("the lane reported Ready"),
                now.management_revision,
                now.request_revision,
            ),
        )
        .unwrap();
    core.boot.shutdown().await.unwrap();
}

impl Core {
    /// What a person does in the shield dialog of `thread`: pins `mode` (or releases the pin).
    fn pin_review(
        &self,
        id: &str,
        thread: &str,
        mode: Option<workbench_protocol::namespaces::settings::SandboxEscalationMode>,
    ) {
        use workbench_protocol::namespaces::settings::SandboxEscalationFeature;
        use workbench_protocol::namespaces::workspace::SetThreadSandboxReview;
        let target = ThreadId::new(thread).unwrap();
        let ReplyPayload::Query(QueryReply::Workspace(WorkspaceReply::ThreadDetail(detail))) = self
            .request(
                &format!("detail-{id}"),
                RequestBody::Query(Query::Workspace(WorkspaceQuery::GetThreadDetail(
                    ThreadTarget {
                        thread: target.clone(),
                    },
                ))),
            )
        else {
            panic!("expected the thread detail");
        };
        self.request(
            id,
            RequestBody::Command(Command::Workspace(
                WorkspaceCommand::SetThreadSandboxReview(SetThreadSandboxReview {
                    thread: target,
                    expected_revision: detail.revision,
                    value: mode.map(|mode| SandboxEscalationFeature {
                        mode,
                        escalate_to_user_on_deny: false,
                    }),
                }),
            )),
        );
    }
}

// Given: a lead conversation that follows the global sandbox review, and no client listing its lanes
// When: a lane is opened, the lead is then pinned to Deny, a second lane is opened, and the lead
//       is released again
// Then: each lane's first decision already uses the value its creator held when it was created:
//       the first follows the global setting, the second holds a copy of Deny, and neither is
//       changed by what the lead does afterwards
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lane_takes_its_creators_sandbox_review_once_when_it_starts() {
    use workbench_protocol::namespaces::settings::SandboxEscalationMode::Off;
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let rt = core.boot.runtime.clone();
    let global = rt.effective_sandbox_review(None);

    let first = rt.open_lane(lead, "first-lane", brief()).unwrap();
    core.phase(&[first.root_run_id], AgentRunPhase::Waiting)
        .await;
    assert_eq!(rt.effective_sandbox_review(Some(&first.thread_id)), global);

    core.pin_review("pin-lead", LEAD, Some(Off));
    let pinned = rt.effective_sandbox_review(Some(LEAD));
    assert_ne!(pinned, global, "the pin changes the lead");
    assert_eq!(
        rt.effective_sandbox_review(Some(&first.thread_id)),
        global,
        "a lane that started earlier is not changed by the pin"
    );

    let second = rt.open_lane(lead, "second-lane", brief()).unwrap();
    core.phase(&[second.root_run_id], AgentRunPhase::Waiting)
        .await;
    assert_eq!(
        rt.effective_sandbox_review(Some(&second.thread_id)),
        pinned,
        "the first decision of the lane is made on a copy of its creator's setting"
    );
    let entry = core
        .sidebar_entry(&second.thread_id)
        .expect("the copy is saved with the lane's first record");
    assert_eq!(entry["sandbox_review"]["origin"], "inherited");

    core.pin_review("release-lead", LEAD, None);
    assert_eq!(rt.effective_sandbox_review(Some(LEAD)), global);
    assert_eq!(
        rt.effective_sandbox_review(Some(&second.thread_id)),
        pinned,
        "the copy is the lane's own"
    );
    assert_eq!(rt.effective_sandbox_review(Some(&first.thread_id)), global);
    core.boot.shutdown().await.unwrap();
}

// Given: a Worker conversation pinned to Deny while the global setting is something else
// When: it hands its work to a lane, with no client listing the lane
// Then: the handed-over lane's first decision already uses a copy of Deny, saved as its own
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handoff_lane_takes_the_source_threads_sandbox_review() {
    use workbench_protocol::namespaces::settings::SandboxEscalationMode::Off;
    let mut core = Core::open().await;
    let rt = core.boot.runtime.clone();
    let global = rt.effective_sandbox_review(None);
    let source = core.send(
        "handoff-source",
        "handoff-source",
        ComposerRole::Worker,
        "coordinate a handoff",
    );
    core.phase(&[source], AgentRunPhase::Waiting).await;
    core.pin_review("pin-source", "handoff-source", Some(Off));
    let pinned = rt.effective_sandbox_review(Some("handoff-source"));
    assert_ne!(pinned, global);
    core.script(source, ContentBlock::ToolUse {
        id: "handoff-fixture".into(),
        name: "handoff_to_lane".into(),
        input: serde_json::json!({"original_request":"coordinate a handoff","escalation_reason":"needs orchestration"}),
    }, "handoff now");
    core.phase(&[source], AgentRunPhase::Done).await;
    let handoff = core
        .boot
        .storage_writer()
        .handoff_for_source(source.to_string())
        .unwrap()
        .unwrap();
    let target: RunId = handoff.target_run_id.parse().unwrap();
    core.phase(&[target], AgentRunPhase::Waiting).await;
    let lane = rt
        .with_storage_reader(|db| db.lane(&handoff.lane_id))
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        rt.effective_sandbox_review(Some(&lane.thread_id)),
        pinned,
        "the lane's first decision is made on a copy of the source thread's setting"
    );
    let entry = core
        .sidebar_entry(&lane.thread_id)
        .expect("the copy is saved with the lane's first record");
    assert_eq!(entry["sandbox_review"]["origin"], "inherited");
    core.boot.shutdown().await.unwrap();
}
