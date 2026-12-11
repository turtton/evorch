//! ADR 0050, local side, end to end: a real lead core (bootstrap, storage, the lane tools, the
//! production link and the shared outbox) against a scripted cluster behind `ClusterLink`. The
//! script answers with the federation protocol's own types and validates both directions.
//!
//! Each test keeps three records that do not read from one another: what the script journaled
//! (the expected ids, fixed by the script), what this core accepted into `federation_notices`,
//! and what the lead's conversation holds (its delivery receipts and its own requests). They must
//! agree. Nothing waits for time: a round of the link is driven to its end, and every wait is for
//! an event the runtime emits. A real cluster core behind `connect-stdio`, with a worker lane
//! writing real reports, is not exercised here (PR-2b).
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use event_bus::{AgentRunPhase, Event, EventKind, EventReceiver, LifecycleEvent};
use evorch_core::backend::HostBackend;
use evorch_core::federation::bridge::{Bridge, Flow, LinkState};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, Role, RunId, RuntimeError};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::commands::{Command, ComposerRole, SendChat};
use workbench_protocol::envelope::*;
use workbench_protocol::ids::*;
use workbench_protocol::namespaces::{ConversationCommand, WorkspaceQuery, WorkspaceReply};
use workbench_protocol::queries::{Query, QueryReply};

#[path = "support/federation_fake.rs"]
mod fake;

const LEAD: &str = "lead";

/// A run with a scripted tool call makes it once; every other turn only says it is idle.
#[derive(Default)]
struct Model {
    scripted: Mutex<HashMap<String, ContentBlock>>,
    /// Every request each run was sent, serialized, in order.
    texts: Mutex<HashMap<String, Vec<String>>>,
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

fn tool(id: &str, name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

fn brief() -> serde_json::Value {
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

struct Core {
    boot: BootstrappedHost,
    backend: HostBackend,
    model: Arc<Model>,
    events: EventReceiver,
    root: std::path::PathBuf,
    _dir: test_socket_dir::SplitDir,
}

impl Core {
    /// A lead core whose default target for its project is the registered cluster `homelab`.
    async fn open() -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(
            root.join("config.toml"),
            format!(
                "version = {}\n[[federation.clusters]]\nname = \"homelab\"\nkind = \"local\"\nlocal_config_dir = \"/unused\"\nprojects = [{{ local = {:?}, remote = \"remote-project\", default = true }}]\n",
                config::CURRENT_VERSION,
                root.to_string_lossy()
            ),
        )
        .unwrap();
        let model = Arc::new(Model::default());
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
            _dir: dir,
        }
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

    fn start_lead(&self) -> RunId {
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
                    submission_id: SubmissionId::new("lead-1").unwrap(),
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

    /// Receives events until `run` reaches `wanted`, and returns the receipts seen on the way.
    async fn phase(&mut self, run: RunId, wanted: AgentRunPhase) -> Vec<String> {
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
    async fn call(&mut self, lead: RunId, id: &str, name: &str, input: serde_json::Value) {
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
    fn conversation(&self, lead: RunId) -> String {
        self.model.texts.lock().unwrap()[&lead.to_string()]
            .last()
            .cloned()
            .unwrap()
    }

    /// Hand every accepted notice to the lead until none is left. A notice that does not wake the
    /// lead (a close, a milestone) is delivered at the start of its next turn, so a turn is given.
    async fn present_all(&mut self, lead: RunId) {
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
    fn received(&self, binding: &str) -> BTreeMap<String, usize> {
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

struct Wired {
    core: Core,
    lead: RunId,
    bridge: Bridge,
    cluster: fake::Shared,
    binding: String,
    lane: String,
    remote: String,
    link: LinkState,
}

/// A lead that has opened a lane (through the real `lane_open`) and a link that has sent it.
async fn wired() -> Wired {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(lead, AgentRunPhase::Waiting).await;
    core.call(
        lead,
        "open-1",
        "lane_open",
        serde_json::json!({"brief": brief()}),
    )
    .await;
    let storage = core.boot.runtime.federation_storage().unwrap();
    let lanes = storage.federated_live_lanes(LEAD.into()).unwrap();
    assert_eq!(
        lanes.len(),
        1,
        "the project default put the lane on the cluster"
    );
    let lane = lanes[0].lane_id.clone();
    let binding = lanes[0].binding_id.clone();
    assert!(
        core.conversation(lead).contains("opening"),
        "the lead was told it is opening"
    );

    let connector = Arc::new(fake::Connector::default());
    let cluster = connector.add("homelab", "instance-1");
    let bridge = Bridge::new(
        storage,
        core.boot.runtime.federation_clusters().to_vec(),
        connector,
        core.boot.runtime.federation_wake_handle(),
        Arc::new(|| {}),
    );
    let mut link = LinkState::default();
    bridge.round(&binding, &mut link).await;
    let remote = format!("remote-{lane}");
    Wired {
        core,
        lead,
        bridge,
        cluster,
        binding,
        lane,
        remote,
        link,
    }
}

// Given: a lead whose lane runs on a cluster, and a cluster that journals a Ready, a milestone, a
//        Failed, a row whose body is damaged, an intervention and then the Closed
// When: the link reads and accepts them (one page is dropped before its commit and read again)
//       and the lead's conversation receives them
// Then: the ids the script journaled, the notices this core accepted and the receipts of the
//       lead's conversation agree, each presented notice exactly once, the damaged row is shown
//       as set aside without blocking the ones after it, and the lane ends with the Closed
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cluster_the_link_and_the_conversation_keep_the_same_ledger() {
    let mut w = wired().await;
    let expected: Vec<(&str, &str)> = vec![
        ("n-ready", "ready"),
        ("n-milestone", "milestone"),
        ("n-failed", "failed"),
        ("n-damaged", "intervention"),
        ("n-input", "intervention"),
        ("n-closed", "closed"),
    ];
    {
        let mut c = w.cluster.lock().unwrap();
        for (id, kind) in &expected {
            c.append_with(
                id,
                &w.remote,
                &w.lane,
                kind,
                *kind == "closed",
                serde_json::json!({"summary": format!("text-of-{id}")}),
            );
            if *id == "n-damaged" {
                c.corrupt_last_body();
            }
        }
        c.drop_after_next_fetch = true;
    }
    assert_eq!(w.bridge.round(&w.binding, &mut w.link).await, Flow::Failed);
    assert_eq!(
        w.core
            .boot
            .runtime
            .federation_storage()
            .unwrap()
            .federation_binding(w.binding.clone())
            .unwrap()
            .unwrap()
            .cursor,
        0,
        "a page that was read and not committed counts for nothing"
    );
    for _ in 0..6 {
        if w.bridge.round(&w.binding, &mut w.link).await == Flow::Idle {
            break;
        }
    }
    w.core.present_all(w.lead).await;

    let storage = w.core.boot.runtime.federation_storage().unwrap();
    // The cluster's record, fixed by the script.
    let journaled: Vec<String> = w
        .cluster
        .lock()
        .unwrap()
        .journal
        .iter()
        .map(|r| r.notice_id.clone())
        .collect();
    assert_eq!(
        journaled,
        expected
            .iter()
            .map(|(id, _)| id.to_string())
            .collect::<Vec<_>>()
    );
    // What this core accepted: every row once, the damaged one set aside.
    let notices = storage.federation_notices(w.binding.clone()).unwrap();
    let accepted: Vec<&str> = notices
        .iter()
        .filter(|n| n.state == "accepted" && n.stream != "local")
        .map(|n| n.notice_id.as_str())
        .collect();
    let set_aside: Vec<&str> = notices
        .iter()
        .filter(|n| n.state == "quarantined")
        .map(|n| n.notice_id.as_str())
        .collect();
    assert_eq!(
        set_aside,
        ["n-damaged"],
        "the damaged body is shown, not hidden"
    );
    assert_eq!(
        accepted,
        ["n-ready", "n-milestone", "n-failed", "n-input", "n-closed"],
        "the rows after the damaged one were accepted"
    );
    assert_eq!(
        storage
            .federation_binding(w.binding.clone())
            .unwrap()
            .unwrap()
            .cursor,
        6,
        "the cursor stands on the terminal row"
    );
    // What the lead's conversation received: one receipt per presented notice.
    let received = w.core.received(&w.binding);
    let wanted: BTreeMap<String, usize> = ["n-ready", "n-failed", "n-input", "n-closed"]
        .into_iter()
        .map(|id| (id.to_owned(), 1))
        .chain(
            // A milestone is replaced by a newer one that has not been presented; here nothing
            // is newer, so it is presented at most once.
            received
                .get("n-milestone")
                .map(|n| ("n-milestone".to_owned(), *n)),
        )
        .collect();
    assert_eq!(received, wanted, "receipts");
    assert!(received.get("n-milestone").is_none_or(|n| *n <= 1));
    // The same notices are in the canonical conversation the provider is sent.
    w.core
        .boot
        .runtime
        .send_message(w.lead, "continue".into())
        .unwrap();
    w.core.phase(w.lead, AgentRunPhase::Waiting).await;
    let conversation = w.core.conversation(w.lead);
    for id in ["n-ready", "n-failed", "n-input", "n-closed"] {
        assert_eq!(
            conversation.matches(&format!("text-of-{id}")).count(),
            1,
            "{id} appears once in the conversation"
        );
    }
    assert_eq!(conversation.matches("text-of-n-damaged").count(), 0);
    assert!(
        conversation.contains("federation_journal_quarantined"),
        "the lead was told a row was set aside"
    );
    // The lane ended with the terminal row; a later instruction is refused for that reason.
    assert_eq!(
        storage
            .federated_lane(w.lane.clone())
            .unwrap()
            .unwrap()
            .state,
        storage::federation_link::FedLaneState::Closed
    );
    let lead = w.lead;
    w.core
        .call(
            lead,
            "send-1",
            "lane_send",
            serde_json::json!({"operation_id": "op-1", "message": "more", "targets": [{"lane_id": w.lane, "expected_management_revision": 1, "expected_brief_revision": 1}]}),
        )
        .await;
    assert!(w.core.conversation(w.lead).contains("federation_ended"));
    assert_eq!(
        w.cluster.lock().unwrap().applied,
        [format!("open-{}", w.lane)],
        "the ended lane was sent nothing"
    );
    let seen: HashSet<_> = w.cluster.lock().unwrap().fetches.iter().copied().collect();
    assert!(seen.contains(&0));
    // The durable references the lead can read again include the cluster's notices.
    let before = w.core.conversation(w.lead).len();
    w.core
        .call(
            w.lead,
            "inbox-1",
            "lane_list",
            serde_json::json!({"notifications_after": ""}),
        )
        .await;
    let conversation = w.core.conversation(w.lead);
    let reply = &conversation[before..];
    assert!(
        reply.contains(r#"\"source\":\"federation\""#) && reply.contains(r#"\"kind\":\"ready\""#),
        "{reply}"
    );
    assert!(reply.contains("next_notifications_after"), "{reply}");
}

// Given: a lead whose lane runs on a cluster that is then restored from a backup under a new
//        instance id
// When: the link next connects
// Then: the binding stops for good with its reason, the lead is woken with a notice that says so
//       and `lane_list` shows the stop for the lane, a send queued afterwards is refused as
//       halted, and nothing is sent to the restored cluster
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_cluster_stops_visibly_for_the_lead() {
    let mut w = wired().await;
    w.cluster.lock().unwrap().instance = "instance-restored".into();
    let mut fresh = LinkState::default();
    assert_eq!(w.bridge.round(&w.binding, &mut fresh).await, Flow::Halted);
    w.core.present_all(w.lead).await;
    let lead = w.lead;
    w.core
        .call(lead, "list-1", "lane_list", serde_json::json!({}))
        .await;
    let conversation = w.core.conversation(lead);
    assert!(
        conversation.contains("federation_binding_halted"),
        "the lead was told"
    );
    assert!(
        conversation.contains("instance_mismatch"),
        "lane_list shows why it stopped"
    );
    let before = w.cluster.lock().unwrap().applied.len();
    w.core
        .call(
            lead,
            "send-2",
            "lane_send",
            serde_json::json!({"operation_id": "op-2", "message": "more", "targets": [{"lane_id": w.lane, "expected_management_revision": 1, "expected_brief_revision": 1}]}),
        )
        .await;
    assert!(w.core.conversation(lead).contains("binding_halted"));
    assert_eq!(w.cluster.lock().unwrap().applied.len(), before);
    assert_eq!(
        w.bridge.round(&w.binding, &mut LinkState::default()).await,
        Flow::Halted
    );
}

// Given: a lead whose cluster lane journaled a blocking question
// When: the lead answers the group with `lane_answer`, and later the link has sent it
// Then: the tool says "queued" and does not say the question is answered; the question stays
//       open for the lead until the cluster has confirmed the answer, the same answer asked for
//       again under the same operation id is the same operation, and once the cluster confirmed
//       it the question is closed and the cluster applied it once
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_is_queued_until_the_cluster_has_confirmed_it() {
    let mut w = wired().await;
    let question = serde_json::json!({
        "id": "q-1", "group_id": "g-1", "management_revision": 1, "routing_revision": 1,
        "heading": "which way", "body": "left or right", "options": [], "blocking": true,
        "answer": null
    });
    w.cluster.lock().unwrap().questions.push(question.clone());
    w.cluster.lock().unwrap().append_with(
        "n-question",
        &w.remote,
        &w.lane,
        "question",
        false,
        serde_json::json!({ "question": question }),
    );
    w.bridge.round(&w.binding, &mut w.link).await;
    w.core.present_all(w.lead).await;
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    assert!(
        storage
            .federated_question_group(LEAD.into(), "g-1".into())
            .unwrap()
            .is_some(),
        "the group is the lead's to answer"
    );

    let lead = w.lead;
    let answer = serde_json::json!({
        "group_id": "g-1", "management_revision": 1, "routing_revision": 1,
        "operation_id": "answer-1",
        "action": {"kind": "answer", "answers": [{"question_id": "q-1", "text": "left"}]}
    });
    w.core
        .call(lead, "answer-call-1", "lane_answer", answer.clone())
        .await;
    assert!(
        w.core.conversation(lead).contains("queued"),
        "the lead is told it is queued"
    );
    assert!(
        storage
            .federated_question_group(LEAD.into(), "g-1".into())
            .unwrap()
            .is_some(),
        "queued is not answered"
    );
    assert!(
        w.cluster
            .lock()
            .unwrap()
            .applied
            .iter()
            .all(|op| op != "answer-1")
    );
    // The cluster applies the answer and no longer holds the question.
    w.cluster.lock().unwrap().questions.clear();

    w.core
        .call(lead, "answer-call-2", "lane_answer", answer.clone())
        .await;
    w.bridge.round(&w.binding, &mut w.link).await;
    w.bridge.round(&w.binding, &mut w.link).await;
    let op = storage
        .federation_outbound(w.binding.clone(), "answer-1".into())
        .unwrap()
        .unwrap();
    assert_eq!(op.state, "done", "the cluster confirmed it");
    assert_eq!(
        w.cluster
            .lock()
            .unwrap()
            .applied
            .iter()
            .filter(|op| *op == "answer-1")
            .count(),
        1,
        "applied once however often it was asked for"
    );
    assert!(
        storage
            .federated_question_group(LEAD.into(), "g-1".into())
            .unwrap()
            .is_none(),
        "closed once confirmed"
    );

    // Asked for again after the cluster has settled it, the same operation is the same operation:
    // its stored result comes back, and nothing is applied a second time.
    let before = w.core.conversation(lead).len();
    w.core
        .call(lead, "answer-call-3", "lane_answer", answer)
        .await;
    let conversation = w.core.conversation(lead);
    let reply = &conversation[before..];
    assert!(reply.contains("accepted"), "the stored result: {reply}");
    assert!(!reply.contains("unknown_group"), "{reply}");
    assert_eq!(
        w.cluster
            .lock()
            .unwrap()
            .applied
            .iter()
            .filter(|op| *op == "answer-1")
            .count(),
        1
    );
}

/// The text of the tool result a request carries for `call_id`, from the conversation as the
/// provider was sent it.
fn tool_result_text(conversation: &str, call_id: &str) -> String {
    let messages: Vec<serde_json::Value> = serde_json::from_str(conversation).unwrap();
    messages
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .find(|block| block["type"] == "tool_result" && block["tool_call_id"] == call_id)
        .and_then(|block| block["content"][0]["text"].as_str().map(str::to_owned))
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

// Given: a lead with a local question group of four, and a lane on a cluster that holds a group
//        of five lead-addressed questions, each within the limits of `ask_user`; the first remote
//        question added to the local page would take it past 16 KiB, and the remote group alone
//        does not fit one page
// When: the lead reads `lane_questions` to the end, every page after the first by the cursor the
//       one before returned
// Then: every page's tool result body is a success of at most 16 KiB, the cursor never passes a
//       question not yet returned, no page repeats one, all nine come back exactly once, and each
//       keeps its group, position, size, options in order, text and revisions
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_questions_of_both_sources_are_paged_within_the_bytes_of_the_result() {
    use event_bus::QuestionPrompt;
    use storage::lane_delivery::LaneQuestionCreated;
    let mut w = wired().await;
    let lead = w.lead;

    // The local group: one `ask_user` call by a local lane of this lead, four full questions.
    let local_lane = w
        .core
        .boot
        .runtime
        .open_lane(lead, "local-1", serde_json::from_value(brief()).unwrap())
        .unwrap();
    w.core
        .phase(local_lane.root_run_id, AgentRunPhase::Waiting)
        .await;
    let prompt = |n: usize| QuestionPrompt {
        heading: format!("local {n} {}", "h".repeat(100)),
        body: format!("local body {n} {}", "b".repeat(2000)),
        options: (0..3)
            .map(|o| format!("option {n}.{o} {}", "o".repeat(240)))
            .collect(),
        blocking: true,
    };
    let LaneQuestionCreated::Created(local) = w
        .core
        .boot
        .runtime
        .request_user_questions(
            local_lane.root_run_id,
            "local group".into(),
            (0..4).map(prompt).collect(),
        )
        .unwrap()
    else {
        panic!("the local group was not created");
    };

    // The remote group: five questions the cluster holds for its lead.
    let remote: Vec<serde_json::Value> = (0..5)
        .map(|n| {
            serde_json::json!({
                "id": format!("remote-q-{n}"), "group_id": "remote-group", "group_title": format!("remote {}", "t".repeat(2000)),
                "group_index": n, "group_size": 5,
                "management_revision": 1, "routing_revision": 3,
                "heading": format!("remote {n} {}", "h".repeat(100)),
                "body": format!("remote body {n} {}", "b".repeat(2000)),
                "options": (0..3).map(|o| format!("remote option {n}.{o} {}", "o".repeat(230))).collect::<Vec<_>>(),
                "blocking": true, "answer": null
            })
        })
        .collect();
    {
        let mut cluster = w.cluster.lock().unwrap();
        cluster.questions = remote.clone();
        for (n, question) in remote.iter().enumerate() {
            cluster.append_with(
                &format!("n-remote-{n}"),
                &w.remote,
                &w.lane,
                "question",
                false,
                serde_json::json!({ "question": question }),
            );
        }
    }
    w.bridge.round(&w.binding, &mut w.link).await;
    w.core.present_all(lead).await;

    let mut expected: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for question in &local {
        expected.insert(question.id.clone(), serde_json::to_value(question).unwrap());
    }
    for question in &remote {
        expected.insert(
            question["id"].as_str().unwrap().to_owned(),
            question.clone(),
        );
    }
    assert_eq!(expected.len(), 9);

    let mut cursor: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    let mut shape = Vec::new();
    for page in 0.. {
        let call_id = format!("questions-{page}");
        let input = match &cursor {
            Some(cursor) => serde_json::json!({ "cursor": cursor }),
            None => serde_json::json!({}),
        };
        w.core.call(lead, &call_id, "lane_questions", input).await;
        let body = tool_result_text(&w.core.conversation(lead), &call_id);
        assert!(body.len() <= 16_384, "page {page} is {} bytes", body.len());
        let parsed: serde_json::Value = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("page {page} is not a success body: {e}: {body}"));
        let items = parsed["questions"].as_array().unwrap();
        assert!(!items.is_empty(), "page {page} makes progress");
        for item in items {
            let id = item["id"].as_str().unwrap().to_owned();
            assert!(!seen.contains(&id), "{id} came twice");
            let original = &expected[&id];
            for field in [
                "group_id",
                "group_index",
                "group_size",
                "heading",
                "body",
                "options",
                "management_revision",
                "routing_revision",
            ] {
                assert_eq!(item[field], original[field], "{id}.{field}");
            }
            seen.push(id);
        }
        let next = parsed["next_cursor"].as_str().map(str::to_owned);
        shape.push((body.len(), items.len(), next.clone()));
        assert_eq!(parsed["has_more"], next.is_some());
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
        assert!(page < 8, "the cursor does not advance");
    }
    println!("pages (body bytes, questions, next cursor): {shape:?}");
    let mut all = seen.clone();
    all.sort();
    assert_eq!(all, expected.keys().cloned().collect::<Vec<_>>());
    assert!(
        shape.len() >= 3,
        "local alone, then the remote group over two pages: {shape:?}"
    );
    // The remote group came in its own order, and no remote question was passed over.
    let remote_order: Vec<_> = seen
        .iter()
        .filter(|id| id.starts_with("remote-q-"))
        .collect();
    assert_eq!(
        remote_order,
        (0..5)
            .map(|n| format!("remote-q-{n}"))
            .collect::<Vec<_>>()
            .iter()
            .collect::<Vec<_>>()
    );
}
