//! The lead side of the federation tests: a real lead core (bootstrap, storage, the lane tools,
//! the shared outbox) whose model is scripted, with helpers to drive and restart it. Shared by
//! the scripted-cluster tests and the tests against a real cluster core.
#![allow(dead_code)]
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use event_bus::{AgentRunPhase, Event, EventKind, EventReceiver, LifecycleEvent};
use evorch_core::backend::HostBackend;
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, Role, RunId, RuntimeError};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::commands::{Command, ComposerRole, SendChat};
use workbench_protocol::envelope::*;
use workbench_protocol::ids::*;
use workbench_protocol::namespaces::{ConversationCommand, WorkspaceQuery, WorkspaceReply};
use workbench_protocol::queries::{Query, QueryReply};

pub const LEAD: &str = "lead";

/// A run with a scripted tool call makes it once; every other turn only says it is idle.
#[derive(Default)]
pub struct Model {
    pub scripted: Mutex<HashMap<String, ContentBlock>>,
    /// Every request each run was sent, serialized, in order.
    pub texts: Mutex<HashMap<String, Vec<String>>>,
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
        self.texts
            .lock()
            .unwrap()
            .entry(invocation.run_id.clone())
            .or_default()
            .push(serde_json::to_string(messages).unwrap());
        let tool = self.scripted.lock().unwrap().remove(&invocation.run_id);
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
        "federation-e2e".into()
    }
}

pub struct Unisolated;

impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

pub fn tool(id: &str, name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

pub fn brief() -> serde_json::Value {
    serde_json::to_value(event_bus::LaneBrief {
        verification_requirements: Default::default(),
        objective: "an independent deliverable".into(),
        inputs: vec![],
        deliverables: vec!["artifact".into()],
        acceptance_criteria: vec!["review".into()],
        constraints: vec![],
        workspace: Default::default(),
        report_policy: event_bus::LanePolicy::Attached,
    })
    .unwrap()
}

pub struct Core {
    pub boot: BootstrappedHost,
    pub backend: HostBackend,
    pub model: Arc<Model>,
    pub events: EventReceiver,
    pub root: std::path::PathBuf,
    pub dir: test_socket_dir::SplitDir,
}

impl Core {
    /// A lead core whose default target for its project is the registered cluster `homelab`
    /// (a core on this machine, which no test here connects to).
    pub async fn open() -> Self {
        Self::open_with(|root| {
            format!(
                "[[federation.clusters]]\nname = \"homelab\"\nkind = \"local\"\nlocal_config_dir = \"/unused\"\nprojects = [{{ local = {:?}, remote = \"remote-project\", default = true }}]\n",
                root.to_string_lossy()
            )
        })
        .await
    }

    /// A lead core with the `[[federation.clusters]]` tables `clusters` writes for its root.
    pub async fn open_with(clusters: impl FnOnce(&std::path::Path) -> String) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(
            root.join("config.toml"),
            format!("version = {}\n{}", config::CURRENT_VERSION, clusters(&root)),
        )
        .unwrap();
        Self::boot(dir, root, Arc::new(Model::default())).await
    }

    async fn boot(
        dir: test_socket_dir::SplitDir,
        root: std::path::PathBuf,
        model: Arc<Model>,
    ) -> Self {
        let boot = BootstrappedHost::open_with_test_seams(
            BootstrapOptions {
                config_dir: root.clone(),
                project_root: root.clone(),
                ownership_root: dir.sockets().to_path_buf(),
            },
            TestSeams {
                model: model.clone(),
                sandbox: Arc::new(Unisolated),
            },
        )
        .await
        .unwrap();
        let backend = HostBackend::new(boot.host.clone(), "federation-e2e".into());
        let events = boot.runtime.event_bus().subscribe();
        Self {
            boot,
            backend,
            model,
            events,
            root,
            dir,
        }
    }

    /// Stop this core and start another on the same directories and model, as a restart does.
    pub async fn restart(mut self) -> Self {
        self.boot.shutdown().await.unwrap();
        let Self {
            boot,
            backend,
            model,
            events,
            root,
            dir,
        } = self;
        // Everything that holds the old core's storage is gone before the next core opens it.
        drop((boot, backend, events));
        Self::boot(dir, root, model).await
    }

    pub fn request(&self, id: &str, body: RequestBody) -> ReplyPayload {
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

    pub fn start_lead(&self) -> RunId {
        self.send_to_lead("lead-1", "coordinate")
    }

    /// The user writes to the lead's thread again, as when resuming a stopped lead.
    pub fn resume_lead(&self) -> RunId {
        static RESUMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = RESUMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.send_to_lead(&format!("lead-resume-{n}"), "resume")
    }

    fn send_to_lead(&self, submission: &str, text: &str) -> RunId {
        let ReplyPayload::Query(QueryReply::Workspace(WorkspaceReply::Projects(projects))) = self
            .request(
                "projects",
                RequestBody::Query(Query::Workspace(WorkspaceQuery::ListProjects(
                    Default::default(),
                ))),
            )
        else {
            panic!("expected the project list");
        };
        let ReplyPayload::Command(reply) = self.request(
            "lead",
            RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(
                SendChat {
                    project: projects.items[0].id.clone(),
                    thread: ThreadId::new(LEAD).unwrap(),
                    submission_id: SubmissionId::new(submission).unwrap(),
                    composer_role: ComposerRole::Orchestrator,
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

    /// Receives events until `run` reaches `wanted`, and returns the receipts seen on the way.
    pub async fn phase(&mut self, run: RunId, wanted: AgentRunPhase) -> Vec<String> {
        let mut delivered = Vec::new();
        loop {
            let event: Event = self.events.recv().await.unwrap();
            match &event.kind {
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to,
                    reason,
                    ..
                }) if run_id == &run.to_string() => {
                    assert_ne!(*to, AgentRunPhase::Error, "{run_id} failed: {reason:?}");
                    if *to == wanted {
                        return delivered;
                    }
                }
                EventKind::Lifecycle(LifecycleEvent::HarnessNoticeDelivered {
                    notification_id,
                    ..
                }) => delivered.push(notification_id.clone()),
                _ => {}
            }
        }
    }

    /// One scripted tool call by the lead, answered by the real lane tool.
    pub async fn call(&mut self, lead: RunId, id: &str, name: &str, input: serde_json::Value) {
        self.model
            .scripted
            .lock()
            .unwrap()
            .insert(lead.to_string(), tool(id, name, input));
        self.boot
            .runtime
            .send_message(lead, format!("call {name}"))
            .unwrap();
        self.phase(lead, AgentRunPhase::Waiting).await;
    }

    /// The text of the lead's last request: its conversation as the provider was sent it.
    pub fn conversation(&self, lead: RunId) -> String {
        self.model.texts.lock().unwrap()[&lead.to_string()]
            .last()
            .cloned()
            .unwrap()
    }

    /// Hand every accepted notice to the lead until none is left. A notice that does not wake the
    /// lead (a close, a milestone) is delivered at the start of its next turn, so a turn is given.
    pub async fn present_all(&mut self, lead: RunId) {
        loop {
            self.boot.runtime.federation_present().await;
            let pending = self
                .boot
                .runtime
                .federation_storage()
                .unwrap()
                .pending_federation_delivery_destinations(String::new())
                .unwrap();
            if pending.is_empty() {
                return;
            }
            self.boot
                .runtime
                .send_message(lead, "continue".into())
                .unwrap();
            self.phase(lead, AgentRunPhase::Waiting).await;
        }
    }

    /// The notices whose delivery this core has recorded as received, by the cluster's id.
    pub fn received(&self, binding: &str) -> BTreeMap<String, usize> {
        let storage = self.boot.runtime.federation_storage().unwrap();
        let conn = rusqlite::Connection::open_with_flags(
            self.root.join("evorch-events.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut statement = conn
            .prepare("SELECT notification_id FROM lane_notifications WHERE source_kind='federation' AND state='acked' AND receipt_prompt_id IS NOT NULL")
            .unwrap();
        let ids: Vec<String> = statement
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut counts = BTreeMap::new();
        for id in ids {
            let notice = storage.federation_notice(id).unwrap().unwrap();
            if notice.binding_id == binding && notice.stream != "local" {
                *counts.entry(notice.notice_id).or_default() += 1;
            }
        }
        counts
    }
}

/// The text of the tool result a request carries for `call_id`, from the conversation as the
/// provider was sent it.
pub fn tool_result_text(conversation: &str, call_id: &str) -> String {
    let messages: Vec<serde_json::Value> = serde_json::from_str(conversation).unwrap();
    messages
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .find(|block| block["type"] == "tool_result" && block["tool_call_id"] == call_id)
        .and_then(|block| block["content"][0]["text"].as_str().map(str::to_owned))
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

impl Core {
    /// After a restart the lead's run is not alive: the startup scan of the outbox restores it,
    /// and this waits, by the events the runtime emits, until nothing is left to present.
    pub async fn present_after_restart(&mut self) {
        loop {
            self.boot.runtime.federation_present().await;
            let pending = self
                .boot
                .runtime
                .federation_storage()
                .unwrap()
                .pending_federation_delivery_destinations(String::new())
                .unwrap();
            if pending.is_empty() {
                return;
            }
            self.events.recv().await.unwrap();
        }
    }
}

impl Core {
    /// A restart that finds the registration changed: the configuration is rewritten with the
    /// `[[federation.clusters]]` tables `clusters` writes for this core's root.
    pub async fn restart_with(self, clusters: impl FnOnce(&std::path::Path) -> String) -> Self {
        std::fs::write(
            self.root.join("config.toml"),
            format!(
                "version = {}\n{}",
                config::CURRENT_VERSION,
                clusters(&self.root)
            ),
        )
        .unwrap();
        self.restart().await
    }
}

/// The `[[federation.clusters]]` table of a cluster named `name` that is the default target of
/// the core's own project.
pub fn cluster_table(name: &str, root: &std::path::Path) -> String {
    format!(
        "[[federation.clusters]]\nname = {name:?}\nkind = \"local\"\nlocal_config_dir = \"/unused\"\nprojects = [{{ local = {:?}, remote = \"remote-project\", default = true }}]\n",
        root.to_string_lossy()
    )
}

/// The newest result of the tool call `call_id`: a call that was asked again under the same id
/// has one result per asking.
pub fn last_tool_result_text(conversation: &str, call_id: &str) -> String {
    let messages: Vec<serde_json::Value> = serde_json::from_str(conversation).unwrap();
    messages
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .rfind(|block| block["type"] == "tool_result" && block["tool_call_id"] == call_id)
        .and_then(|block| block["content"][0]["text"].as_str().map(str::to_owned))
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}
