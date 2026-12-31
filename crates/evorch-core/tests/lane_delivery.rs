//! Lane notifications through the production core: the real `BootstrappedHost` wiring (owner,
//! storage, command service and its delivery host) behind `HostBackend`. No test binds a
//! delivery destination; whatever binds it is the bootstrap. Only the model is scripted.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use workbench_protocol::namespaces::{ConversationCommand, WorkspaceQuery, WorkspaceReply};

use event_bus::lane::LaneDeliveryBinding;
use event_bus::{AgentRunPhase, Event, EventKind, EventReceiver, LifecycleEvent, ToolEvent};
use evorch_core::backend::HostBackend;
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::lane_delivery::LaneDeliveryOutcome;
use runtime::{AgentInvocationContext, AgentModel, Role, RunId, RuntimeError};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_protocol::commands::{Command, ComposerRole, SendChat};
use workbench_protocol::envelope::*;
use workbench_protocol::ids::*;
use workbench_protocol::queries::{Query, QueryReply};

const LEAD: &str = "lead";
const REPORT: &str = "core delivery report summary";
const ANSWER: &str = "core delivery lead answer";

#[derive(Clone)]
struct Held {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

/// A run with a scripted tool call makes it once, a run listed in `finishing` ends its turn
/// with `finish`, and every other turn only says it is idle and waits.
#[derive(Default)]
struct Model {
    finishing: Mutex<HashSet<String>>,
    /// A run listed here fails every model call it makes.
    failing: Mutex<HashSet<String>>,
    /// A run listed here holds its next model call until released: it has `entered` it once the
    /// call is made (the run is then Running) and goes on when `release` is notified.
    held: Mutex<HashMap<String, Held>>,
    scripted: Mutex<HashMap<String, ContentBlock>>,
    /// Calls for a run that does not exist yet (a delegated child): the first run whose first
    /// request carries the marker takes them, one per model call.
    unstarted: Mutex<Vec<(String, VecDeque<ContentBlock>)>>,
    queued: Mutex<HashMap<String, VecDeque<ContentBlock>>>,
    /// (run, needle, call): the first request of the run that holds the needle gets the call.
    on_sight: Mutex<Vec<(String, String, ContentBlock)>>,
    /// Every message each run was sent, serialized, in request order.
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
        let sent = serde_json::to_string(messages).unwrap();
        if !self.texts.lock().unwrap().contains_key(&invocation.run_id) {
            let mut unstarted = self.unstarted.lock().unwrap();
            if let Some(at) = unstarted
                .iter()
                .position(|(marker, _)| sent.contains(marker))
            {
                let (_, calls) = unstarted.remove(at);
                let run = invocation.run_id.clone();
                self.queued.lock().unwrap().insert(run, calls);
            }
        }
        let sighted = {
            let mut on_sight = self.on_sight.lock().unwrap();
            on_sight
                .iter()
                .position(|(run, needle, _)| *run == invocation.run_id && sent.contains(needle))
                .map(|at| on_sight.remove(at).2)
        };
        self.texts
            .lock()
            .unwrap()
            .entry(invocation.run_id.clone())
            .or_default()
            .push(sent);
        let held = self.held.lock().unwrap().remove(&invocation.run_id);
        if let Some(held) = held {
            held.entered.notify_one();
            held.release.notified().await;
        }
        if self.failing.lock().unwrap().contains(&invocation.run_id) {
            return Err(RuntimeError::Model {
                reason: "injected failure".into(),
            });
        }
        let scripted = sighted.or_else(|| self.scripted.lock().unwrap().remove(&invocation.run_id));
        let scripted = scripted.or_else(|| {
            let mut queued = self.queued.lock().unwrap();
            queued
                .get_mut(&invocation.run_id)
                .and_then(VecDeque::pop_front)
        });
        let finish = self.finishing.lock().unwrap().contains(&invocation.run_id);
        let tool = scripted.or_else(|| {
            finish.then(|| ContentBlock::ToolUse {
                id: format!("finish-{}", messages.len()),
                name: "finish".into(),
                input: serde_json::json!({"result":"complete"}),
            })
        });
        let tool_use = matches!(tool, Some(ContentBlock::ToolUse { .. }));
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
        "core-lane-delivery".into()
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

fn tool(id: &str, name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

struct Core {
    boot: BootstrappedHost,
    backend: HostBackend,
    model: Arc<Model>,
    events: EventReceiver,
    /// Questions the bus announced, in order.
    questions: Vec<event_bus::UserQuestion>,
    /// What each completed tool call returned, by call id, and whether it failed.
    outputs: HashMap<String, (bool, String)>,
    _dir: test_socket_dir::SplitDir,
}

impl Core {
    async fn open() -> Self {
        // Owner hosts bind a unix socket below the ownership root, so the path stays short.
        let dir = test_socket_dir::SplitDir::new();
        let root = dir.path().canonicalize().unwrap();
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
        Self::over(dir, boot, model)
    }

    fn over(dir: test_socket_dir::SplitDir, boot: BootstrappedHost, model: Arc<Model>) -> Self {
        let backend = HostBackend::new(boot.host.clone(), "core-lane-delivery".into());
        let events = boot.runtime.event_bus().subscribe();
        Self {
            boot,
            backend,
            model,
            events,
            questions: Vec::new(),
            outputs: HashMap::new(),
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

    /// Starts the lead conversation the way a client does, through the core backend.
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

    async fn next_event(&mut self) -> Event {
        let event = self.events.recv().await.unwrap();
        // Shown only when the test fails: what the runtime did up to the point it stopped.
        match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) => eprintln!("phase {run_id} -> {to:?} {reason:?}"),
            EventKind::Diagnostic(d) => {
                eprintln!(
                    "diagnostic {} {} {} thread={:?}",
                    d.source, d.code, d.detail, d.thread_id
                );
            }
            _ => (),
        }
        if let EventKind::Tool(ToolEvent::UserQuestionUpdated { question }) = &event.kind {
            self.questions.push(question.clone());
        }
        if let EventKind::Tool(ToolEvent::ToolCompleted {
            call_id,
            is_error,
            output,
            ..
        }) = &event.kind
        {
            let output = output.clone().unwrap_or_default();
            self.outputs.insert(call_id.clone(), (*is_error, output));
        }
        event
    }

    /// Receives events until every run in `runs` has reached `wanted`, in any order.
    async fn phase(&mut self, runs: &[RunId], wanted: AgentRunPhase) {
        let mut pending: HashSet<String> = runs.iter().map(ToString::to_string).collect();
        while !pending.is_empty() {
            let event = self.next_event().await;
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) = &event.kind
                && pending.contains(run_id)
            {
                assert_ne!(*to, AgentRunPhase::Error, "{run_id} failed: {reason:?}");
                if *to == wanted {
                    pending.remove(run_id);
                }
            }
        }
    }

    /// Ends `run` through its own `finish` call.
    async fn finish(&self, run: RunId) {
        self.model.finishing.lock().unwrap().insert(run.to_string());
        self.boot
            .runtime
            .send_message(run, "finish independently".into())
            .unwrap();
        self.boot.runtime.wait(run).await.unwrap();
        self.model
            .finishing
            .lock()
            .unwrap()
            .remove(&run.to_string());
        assert_eq!(
            self.boot.runtime.inspect_agent(run).unwrap().phase,
            AgentRunPhase::Done
        );
    }

    fn script(&self, run: RunId, call: ContentBlock, prompt: &str) {
        self.model
            .scripted
            .lock()
            .unwrap()
            .insert(run.to_string(), call);
        self.boot.runtime.send_message(run, prompt.into()).unwrap();
    }

    /// A drive another flight (the runtime's own trigger) may hold is repeated until it is
    /// ours; every flight ends, so this is bounded by the runtime and not by a clock.
    async fn drive(&self, thread: &str) -> LaneDeliveryOutcome {
        loop {
            match self
                .boot
                .runtime
                .drive_lane_deliveries(thread)
                .await
                .unwrap()
            {
                LaneDeliveryOutcome::Busy => tokio::task::yield_now().await,
                outcome => return outcome,
            }
        }
    }

    /// Holds the next model call of `run`; see [`Model::held`].
    fn hold_next_call(&self, run: RunId) -> Held {
        let held = Held {
            entered: Arc::default(),
            release: Arc::default(),
        };
        self.model
            .held
            .lock()
            .unwrap()
            .insert(run.to_string(), held.clone());
        held
    }

    fn saw(&self, run: RunId, needle: &str) -> bool {
        self.model.texts.lock().unwrap()[&run.to_string()]
            .iter()
            .any(|request| request.contains(needle))
    }
}

#[path = "lane_delivery/automatic_wake_stop.rs"]
mod automatic_wake_stop;
#[cfg(target_os = "linux")]
#[path = "lane_delivery/ref_access.rs"]
mod ref_access;
#[path = "lane_delivery/report_refs.rs"]
mod report_refs;

fn brief() -> event_bus::LaneBrief {
    event_bus::LaneBrief {
        verification_requirements: Default::default(),
        objective: "an independent deliverable".into(),
        inputs: vec![],
        deliverables: vec!["artifact".into()],
        acceptance_criteria: vec!["review".into()],
        constraints: vec![],
        workspace: Default::default(),
        report_policy: event_bus::LanePolicy::Attached,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_core_bootstrap_delivers_a_lane_report_and_a_lead_answer_by_restoring_finished_roots() {
    let mut core = Core::open().await;
    assert_eq!(
        core.boot.runtime.lane_delivery_binding(),
        LaneDeliveryBinding::Bound,
        "the bootstrap, not the test, binds delivery"
    );
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "core-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    core.finish(lead).await;

    // Report: the finished lead is restored by the bootstrap's host to receive it.
    core.script(
        lane.root_run_id,
        tool(
            "report",
            "lane_report",
            serde_json::json!({"status":"ready","summary":REPORT,"artifact_refs":[{"kind":"path","path":"artifact:one"}]}),
        ),
        "report the milestone",
    );
    core.phase(&[lead, lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    core.drive(LEAD).await;
    assert!(
        core.saw(lead, REPORT),
        "the restored lead received the lane report"
    );

    // Answer: the lane asks and ends, so both it and the lead are finished when the answer is
    // sent, and the answer has to restore the lane.
    core.model
        .finishing
        .lock()
        .unwrap()
        .insert(lane.root_run_id.to_string());
    core.script(
        lane.root_run_id,
        tool(
            "ask",
            "ask_user",
            serde_json::json!({"title":"Which task scope?","questions":[{"heading":"Scope","body":"Which task scope?","blocking":false}]}),
        ),
        "ask the managing lead",
    );
    core.boot.runtime.wait(lane.root_run_id).await.unwrap();
    core.model
        .finishing
        .lock()
        .unwrap()
        .remove(&lane.root_run_id.to_string());
    assert_eq!(
        core.boot
            .runtime
            .inspect_agent(lane.root_run_id)
            .unwrap()
            .phase,
        AgentRunPhase::Done
    );
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    core.drive(LEAD).await;
    // drive() does not consume bus events. Waiting can precede this delivery,
    // so wait for the announcement instead of inspecting an earlier snapshot.
    let question = loop {
        if let Some(question) = core
            .questions
            .iter()
            .find(|q| q.body == "Which task scope?")
        {
            break question.clone();
        }
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Error,
            reason,
            ..
        }) = core.next_event().await.kind
        {
            panic!("{run_id} failed before the question announcement: {reason:?}");
        }
    };

    core.model.scripted.lock().unwrap().insert(
        lane.root_run_id.to_string(),
        tool("read-answer", "user_answers", serde_json::json!({})),
    );
    core.script(
        lead,
        tool(
            "answer",
            "lane_answer",
            serde_json::json!({
                "group_id": question.group_id,
                "management_revision": question.management_revision.unwrap(),
                "routing_revision": question.routing_revision,
                "operation_id": "core-answer",
                "action": {"kind": "answer", "answers": [{"question_id": question.id, "text": ANSWER}]}
            }),
        ),
        "answer the pending lane question",
    );
    core.phase(&[lead, lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    core.drive(LEAD).await;
    core.drive(&lane.thread_id).await;

    let stored = core
        .boot
        .runtime
        .user_question(&question.id)
        .unwrap()
        .unwrap();
    assert!(matches!(
        stored.answer_origin,
        Some(event_bus::AnswerOrigin::LaneLead { .. })
    ));
    assert!(
        core.saw(lane.root_run_id, ANSWER),
        "the restored lane could read the lead's answer"
    );
    assert_eq!(core.drive(LEAD).await, LaneDeliveryOutcome::Empty);
    assert_eq!(
        core.drive(&lane.thread_id).await,
        LaneDeliveryOutcome::Empty,
        "every notification was acknowledged"
    );
    core.boot.shutdown().await.unwrap();
}

#[derive(Clone, Default)]
struct EpochLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for EpochLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl EpochLog {
    fn capture() -> Self {
        use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

        let log = Self::default();
        let sink = log.clone();
        tracing_subscriber::registry()
            .with(evorch_core::logging::file_layer(move || sink.clone()))
            .try_init()
            .expect("the test process has no other tracing subscriber");
        log
    }

    fn changes_from(&self, previous_epoch: u64) -> String {
        let captured = self.0.lock().unwrap();
        let text = String::from_utf8_lossy(&captured);
        let previous_epoch = format!("previous_epoch={previous_epoch} ");
        let lines = text
            .lines()
            .filter(|line| {
                line.contains("event=\"epoch_changed\"") && line.contains(&previous_epoch)
            })
            .collect::<Vec<_>>();
        if lines.is_empty() {
            format!("no epoch_changed line for {previous_epoch:?}")
        } else {
            lines.join("\n")
        }
    }

    fn reason_for(&self, previous_epoch: u64, epoch: u64) -> Option<String> {
        let captured = self.0.lock().unwrap();
        let text = String::from_utf8_lossy(&captured);
        let previous_epoch = format!("previous_epoch={previous_epoch}");
        let epoch = format!("epoch={epoch}");
        text.lines().find_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            if !fields.contains(&"event=\"epoch_changed\"")
                || !fields.contains(&previous_epoch.as_str())
                || !fields.contains(&epoch.as_str())
            {
                return None;
            }
            fields.iter().find_map(|field| {
                field
                    .strip_prefix("reason=\"")
                    .and_then(|reason| reason.strip_suffix('"'))
                    .map(str::to_owned)
            })
        })
    }
}

/// What a client that subscribed before an action is told about afterwards.
struct Client {
    subscription: workbench_host::subscriptions::Subscription,
    epoch_log: Option<EpochLog>,
}

enum WaitResult<T> {
    Event(T),
    Resync {
        reason: workbench_protocol::events::ResyncReason,
        start_cursor: workbench_protocol::events::EventCursor,
        resync_cursor: workbench_protocol::events::EventCursor,
        epoch_diagnostics: String,
        logged_reason: Option<String>,
    },
}

impl Client {
    fn with_epoch_log(mut self, log: EpochLog) -> Self {
        self.epoch_log = Some(log);
        self
    }

    /// Waits for the next event `wanted` accepts. The core announces what changed after it is
    /// stored, so a read made once this returns already sees the change.
    async fn until_or_resync<T>(
        &mut self,
        waiting_for: &str,
        wanted: impl Fn(&workbench_protocol::events::UiEvent) -> Option<T>,
    ) -> WaitResult<T> {
        let subscription_id = self.subscription.started.subscription_id.clone();
        let start_cursor = self.subscription.started.high_water;
        let mut last_cursor = start_cursor;
        loop {
            let Some(envelope) = self.subscription.recv().await else {
                let epoch_diagnostics = self
                    .epoch_log
                    .as_ref()
                    .map(|log| log.changes_from(start_cursor.core_epoch.get()))
                    .unwrap_or_else(|| "not captured".into());
                panic!(
                    "subscription {subscription_id:?} ended while waiting for {waiting_for}; \
                     start cursor {start_cursor:?}, last cursor {last_cursor:?}; \
                     epoch_changed diagnostics: {epoch_diagnostics}"
                );
            };
            last_cursor = envelope.cursor;
            if let workbench_protocol::events::UiEvent::Projection(
                workbench_protocol::namespaces::ProjectionEvent::ResyncRequired { reason },
            ) = &envelope.event
            {
                let epoch_diagnostics = self
                    .epoch_log
                    .as_ref()
                    .map(|log| log.changes_from(start_cursor.core_epoch.get()))
                    .unwrap_or_else(|| "not captured".into());
                let logged_reason = self.epoch_log.as_ref().and_then(|log| {
                    log.reason_for(start_cursor.core_epoch.get(), last_cursor.core_epoch.get())
                });
                return WaitResult::Resync {
                    reason: *reason,
                    start_cursor,
                    resync_cursor: last_cursor,
                    epoch_diagnostics: format!(
                        "subscription {subscription_id:?} required resync while waiting for \
                         {waiting_for}: {reason:?}; start cursor {start_cursor:?}, \
                         resync cursor {last_cursor:?}; epoch_changed diagnostics: \
                         {epoch_diagnostics}"
                    ),
                    logged_reason,
                };
            }
            if let Some(found) = wanted(&envelope.event) {
                return WaitResult::Event(found);
            }
        }
    }

    /// Waits for the next event `wanted` accepts. The core announces what changed after it is
    /// stored, so a read made once this returns already sees the change.
    async fn until<T>(
        &mut self,
        waiting_for: &str,
        wanted: impl Fn(&workbench_protocol::events::UiEvent) -> Option<T>,
    ) -> T {
        match self.until_or_resync(waiting_for, wanted).await {
            WaitResult::Event(found) => found,
            WaitResult::Resync {
                epoch_diagnostics, ..
            } => panic!("{epoch_diagnostics}"),
        }
    }

    async fn lane_changed(&mut self, lane_id: &str) {
        let waiting_for = format!("lane {lane_id:?} change");
        self.until(&waiting_for, |event| match event {
            workbench_protocol::events::UiEvent::Lanes(
                workbench_protocol::namespaces::LanesEvent::LaneChanged { lane, .. },
            ) if lane.lane_id.as_str() == lane_id => Some(()),
            _ => None,
        })
        .await;
    }

    async fn working_note_changed(
        &mut self,
        core: &Core,
        thread: &str,
        previous_seq: Option<workbench_protocol::wire::Sequence>,
    ) -> workbench_protocol::namespaces::execution::ThreadExecution {
        use workbench_protocol::events::{ResyncReason, UiEvent};
        use workbench_protocol::namespaces::ExecutionEvent;

        let waiting_for =
            format!("working note change for thread {thread:?} after {previous_seq:?}");
        loop {
            match self
                .until_or_resync(&waiting_for, |event| match event {
                    UiEvent::Execution(ExecutionEvent::ThreadExecutionChanged {
                        thread: changed,
                        ..
                    }) if changed.as_str() == thread => Some(()),
                    _ => None,
                })
                .await
            {
                WaitResult::Event(()) => {}
                WaitResult::Resync {
                    reason: ResyncReason::EpochChanged,
                    epoch_diagnostics,
                    ..
                } => {
                    eprintln!("{epoch_diagnostics}");
                    // An epoch change can discard the queued invalidation. Install the fresh
                    // cut before rereading execution (the note itself is not a snapshot item),
                    // so a write that hasn't happened yet can still be heard on the new stream.
                    self.subscription = core.client().subscription;
                }
                WaitResult::Resync {
                    epoch_diagnostics, ..
                } => panic!("{epoch_diagnostics}"),
            }
            // The invalidation for an entry already read during resync may still be queued.
            let execution = core.execution(thread);
            if execution.ledger.as_ref().map(|note| note.seq) > previous_seq {
                return execution;
            }
        }
    }
}

impl Core {
    /// A client subscribed to one thread only.
    fn client_of(&self, thread: &str) -> Client {
        let host = self.boot.host.lock().unwrap();
        Client {
            subscription: host
                .projection()
                .subscribe_with_snapshot(&workbench_protocol::events::Subscribe {
                    scope: workbench_protocol::events::SubscriptionScope::Thread {
                        thread: ThreadId::new(thread).unwrap(),
                    },
                    after: None,
                })
                .unwrap(),
            epoch_log: None,
        }
    }

    fn client(&self) -> Client {
        let host = self.boot.host.lock().unwrap();
        Client {
            subscription: host
                .projection()
                .subscribe_with_snapshot(&workbench_protocol::events::Subscribe {
                    scope: workbench_protocol::events::SubscriptionScope::All,
                    after: None,
                })
                .unwrap(),
            epoch_log: None,
        }
    }

    fn query(&self, id: &str, query: Query) -> QueryReply {
        match self.request(id, RequestBody::Query(query)) {
            ReplyPayload::Query(reply) => reply,
            other => panic!("{other:?}"),
        }
    }

    fn read_subscription_cut(
        &self,
        started: &workbench_protocol::events::SubscriptionStarted,
    ) -> Vec<workbench_protocol::events::SnapshotItem> {
        let snapshot_id = started
            .snapshot_id
            .as_ref()
            .expect("a fresh subscription must start with a snapshot");
        let mut page = started
            .initial_page
            .clone()
            .expect("a snapshot subscription must include its initial page");
        let mut items = std::mem::take(&mut page.items);
        let mut visited = HashSet::new();
        while let Some(cursor) = page.next_cursor.take() {
            assert!(
                visited.insert(cursor.to_string()),
                "snapshot page cursor repeated"
            );
            let QueryReply::Projection(
                workbench_protocol::namespaces::projection::ProjectionReply::Snapshot(next),
            ) = self.query(
                "lane-resync-snapshot",
                Query::Projection(
                    workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(
                        workbench_protocol::queries::ReadSnapshot {
                            snapshot_id: snapshot_id.clone(),
                            page: workbench_protocol::queries::PageRequest {
                                cursor: Some(cursor),
                                limit: workbench_protocol::limits::MAX_PAGE_SIZE,
                            },
                        },
                    ),
                ),
            )
            else {
                panic!("expected the next page of the resync snapshot");
            };
            assert_eq!(&next.snapshot_id, snapshot_id, "snapshot id changed");
            assert_eq!(
                next.high_water, started.high_water,
                "snapshot cut changed while reading its pages"
            );
            page = next.page;
            items.extend(page.items.iter().cloned());
        }
        items
    }

    fn lane_detail(&self, lane_id: &str) -> workbench_protocol::namespaces::lanes::LaneDetail {
        let QueryReply::Lanes(workbench_protocol::namespaces::LanesReply::Lane(detail)) = self
            .query(
                "lane-detail",
                Query::Lanes(workbench_protocol::namespaces::LanesQuery::GetLane {
                    lane_id: workbench_protocol::lane_attention::LaneId::new(lane_id).unwrap(),
                }),
            )
        else {
            panic!("a lane detail was expected");
        };
        *detail
    }

    fn execution(
        &self,
        thread: &str,
    ) -> workbench_protocol::namespaces::execution::ThreadExecution {
        let QueryReply::Execution(workbench_protocol::namespaces::ExecutionReply::ThreadExecution(
            execution,
        )) = self.query(
            "thread-execution",
            Query::Execution(
                workbench_protocol::namespaces::ExecutionQuery::GetThreadExecution(
                    workbench_protocol::commands::ThreadTarget {
                        thread: ThreadId::new(thread).unwrap(),
                    },
                ),
            ),
        )
        else {
            panic!("a thread execution was expected");
        };
        *execution
    }

    fn project(&self) -> ProjectId {
        let QueryReply::Workspace(WorkspaceReply::Projects(projects)) = self.query(
            "project-of",
            Query::Workspace(WorkspaceQuery::ListProjects(Default::default())),
        ) else {
            panic!("expected the project list");
        };
        projects.items[0].id.clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_stop_and_continue_reach_every_client_and_the_held_notice_is_delivered() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "stop-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    assert!(!core.lane_detail(&lane.lane_id).delivery.held);

    // The operator stops the lead: both clients are told, and the ledger says it is held.
    let mut clients = [core.client(), core.client()];
    core.boot
        .runtime
        .stop(lead, runtime::StopScope::SelfOnly)
        .unwrap();
    core.phase(&[lead], AgentRunPhase::Stopped).await;
    for client in &mut clients {
        client.lane_changed(&lane.lane_id).await;
    }
    assert!(core.lane_detail(&lane.lane_id).delivery.held);

    // A report made while the lead is stopped stays held and is not shown to it.
    core.script(
        lane.root_run_id,
        tool(
            "report",
            "lane_report",
            serde_json::json!({"status":"ready","summary":REPORT,"artifact_refs":[{"kind":"path","path":"artifact:held"}]}),
        ),
        "report while the lead is stopped",
    );
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    assert!(!core.saw(lead, REPORT));
    assert!(core.lane_detail(&lane.lane_id).delivery.held);

    // Continue: both clients are told again, and the held report reaches the lead.
    let mut clients = [core.client(), core.client()];
    let ReplyPayload::Command(_) = core.request(
        "continue",
        RequestBody::Command(Command::Conversation(ConversationCommand::ContinueChat(
            workbench_protocol::commands::ContinueChat {
                project: core.project(),
                thread: ThreadId::new(LEAD).unwrap(),
                composer_role: ComposerRole::Orchestrator,
                model_preference: None,
            },
        ))),
    ) else {
        panic!("expected a command reply");
    };
    for client in &mut clients {
        client.lane_changed(&lane.lane_id).await;
    }
    let outcome = core.drive(LEAD).await;
    // The delivery ACK means the notice was committed to the lead's input,
    // not that the provider has seen it. Continue may also run a turn first.
    let lead_id = lead.to_string();
    while !core.saw(lead, REPORT) {
        let event = core.next_event().await;
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = event.kind
            && run_id == lead_id
        {
            assert!(
                !matches!(
                    to,
                    AgentRunPhase::Error | AgentRunPhase::Done | AgentRunPhase::Stopped
                ),
                "lead ended before seeing the held report: {to:?} {reason:?}; delivery: {outcome:?}"
            );
        }
    }
    assert!(!core.lane_detail(&lane.lane_id).delivery.held);
    core.boot.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_working_note_written_or_cleared_alone_reaches_every_client() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    assert!(core.execution(LEAD).ledger.is_none());

    let mut clients = [core.client(), core.client()];
    core.script(
        lead,
        tool(
            "note-1",
            "working_note_write",
            serde_json::json!({"body":"first working note"}),
        ),
        "write the working note",
    );
    let mut written_seqs = Vec::new();
    for client in &mut clients {
        let written = client.working_note_changed(&core, LEAD, None).await;
        assert!(written.goal.is_none());
        let note = written.ledger.expect("the write is an entry");
        assert_eq!(note.body, "first working note");
        written_seqs.push(note.seq);
    }

    // Clearing is a note too: the view follows it although the goal never changed.
    core.script(
        lead,
        tool(
            "note-2",
            "working_note_write",
            serde_json::json!({"body":""}),
        ),
        "clear the working note",
    );
    for (client, written_seq) in clients.iter_mut().zip(written_seqs) {
        let cleared = client
            .working_note_changed(&core, LEAD, Some(written_seq))
            .await;
        assert!(cleared.goal.is_none());
        let note = cleared.ledger.expect("the clear is an entry");
        assert!(note.body.is_empty());
        assert!(note.seq > written_seq);
    }
    core.boot.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detach_reaches_the_lead_that_detached_the_lane_and_the_lane_thread_when_scoped() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "detach-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    let revision = core.lane_detail(&lane.lane_id).summary.management_revision;

    // Each client sees only its own thread: the lead's and the lane's.
    // Waiting is a runtime event, not a projection barrier. Finish a refresh
    // before asking for thread scopes, which are checked against the last
    // completed projection if the background refresh is still in flight.
    core.boot
        .host
        .lock()
        .unwrap()
        .projection()
        .refresh()
        .unwrap();
    let (mut of_lead, mut of_lane) = (core.client_of(LEAD), core.client_of(&lane.thread_id));
    let ReplyPayload::Command(_) = core.request(
        "detach",
        RequestBody::Command(Command::Lanes(
            workbench_protocol::namespaces::LanesCommand::ManageLane(
                workbench_protocol::lane_management::ManageLane {
                    request: workbench_protocol::lane_management::LaneManagementRequest {
                        operation_id:
                            workbench_protocol::lane_management::LaneManagementOperationId::new(
                                "detach-1",
                            )
                            .unwrap(),
                        lane_id: workbench_protocol::lane_attention::LaneId::new(&lane.lane_id)
                            .unwrap(),
                        expected_management_revision: revision,
                        action: workbench_protocol::lane_management::LaneManagementAction::Detach,
                    },
                    expected_family_revision: None,
                },
            ),
        )),
    ) else {
        panic!("expected a command reply");
    };
    // The lane has no lead now, yet the lead that managed it hears of the detach.
    let waiting_for = format!("detach update for lane {:?}", lane.lane_id);
    for client in [&mut of_lead, &mut of_lane] {
        let detached = client
            .until(&waiting_for, |event| match event {
                workbench_protocol::events::UiEvent::Lanes(
                    workbench_protocol::namespaces::LanesEvent::LaneChanged {
                        lane: changed, ..
                    },
                ) if changed.lane_id.as_str() == lane.lane_id => Some(changed.clone()),
                _ => None,
            })
            .await;
        assert!(detached.lead_thread_id.is_none());
    }
    core.boot.shutdown().await.unwrap();
}

/// What the close dialog of a lane relies on: its preview counts a question that no client is told
/// of, because it is not for the user, and the committed row of the call that asked it names the
/// tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_childs_question_to_its_parent_reaches_clients_as_a_committed_call_and_is_counted_then() {
    use workbench_protocol::events::UiEvent;
    use workbench_protocol::namespaces::{
        ConversationEvent, LanesQuery, LanesReply, QuestionsEvent, lanes::LaneClosePreview,
    };

    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "question-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    let first_call = Held {
        entered: Arc::default(),
        release: Arc::default(),
    };
    let child = {
        // The child's first model call takes this lock: it finds the entry whenever it comes.
        let mut held = core.model.held.lock().unwrap();
        let child = core
            .boot
            .runtime
            .delegate_background_as_child(
                lane.root_run_id,
                Role::Worker,
                "work for the lane",
                runtime::RunConfig::default(),
            )
            .unwrap();
        held.insert(child.to_string(), first_call.clone());
        child
    };
    core.model.scripted.lock().unwrap().insert(
        child.to_string(),
        tool(
            "ask",
            "ask_user",
            serde_json::json!({"title":"Which scope?","questions":[{"heading":"Scope","body":"Which scope?","blocking":false}]}),
        ),
    );
    first_call.entered.notified().await;
    let preview = |core: &Core| -> LaneClosePreview {
        let QueryReply::Lanes(LanesReply::LaneClosePreview(preview)) = core.query(
            "close-preview",
            Query::Lanes(LanesQuery::GetLaneClosePreview {
                lane_id: workbench_protocol::lane_attention::LaneId::new(&lane.lane_id).unwrap(),
            }),
        ) else {
            panic!("a close preview was expected");
        };
        *preview
    };
    let before = preview(&core);
    assert_eq!(before.open_question_count, 0);

    // A run's rows are announced once the projection holds the run.
    core.boot
        .host
        .lock()
        .unwrap()
        .projection()
        .refresh()
        .unwrap();
    let mut client = core.client();
    // The child stays at work after the call, so that whether it works does not change either.
    let next_call = core.hold_next_call(child);
    first_call.release.notify_one();
    let not_announced = |event: &UiEvent| {
        assert!(
            !matches!(
                event,
                UiEvent::Questions(QuestionsEvent::QuestionChanged { .. })
            ),
            "{event:?}"
        );
    };
    client
        .until("the committed row of ask_user", |event| {
            not_announced(event);
            let UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) = event
            else {
                return None;
            };
            let tool = message.tool.as_ref()?;
            (tool.tool_name == "ask_user").then(|| {
                assert_eq!(message.run.as_str(), child.to_string());
                assert_eq!(message.thread.as_str(), lane.thread_id);
            })
        })
        .await;
    let after = preview(&core);
    assert_eq!(after.open_question_count, 1);
    assert_eq!(
        LaneClosePreview {
            open_question_count: 0,
            ..after
        },
        before,
        "nothing else the dialog shows, and no revision a close names, tells of it"
    );
    next_call.release.notify_one();
    core.boot.shutdown().await.unwrap();
}

impl Core {
    /// A person ends the lane from the screen, with the revisions the close dialog read.
    fn close_by_hand(&self, lane_id: &str, request_id: &str) {
        use workbench_protocol::lane_management::{CloseLane, HumanLaneCloseKind};
        use workbench_protocol::namespaces::{LanesCommand, LanesQuery, LanesReply};

        let lane_id = workbench_protocol::lane_attention::LaneId::new(lane_id).unwrap();
        let QueryReply::Lanes(LanesReply::LaneClosePreview(preview)) = self.query(
            &format!("{request_id}-preview"),
            Query::Lanes(LanesQuery::GetLaneClosePreview {
                lane_id: lane_id.clone(),
            }),
        ) else {
            panic!("a close preview was expected");
        };
        let ReplyPayload::Command(_) = self.request(
            request_id,
            RequestBody::Command(Command::Lanes(LanesCommand::CloseLane(CloseLane {
                lane_id,
                kind: HumanLaneCloseKind::Complete,
                ready_seq: None,
                expected_management_revision: preview.management_revision,
                expected_request_revision: preview.request_revision,
                note: "checked by hand".into(),
            }))),
        ) else {
            panic!("expected a command reply");
        };
    }
}

impl Client {
    /// Waits for the lane to be announced with its close standing (`true`) or gone (`false`).
    async fn lane_close(
        &mut self,
        core: &Core,
        thread: &str,
        stage: &str,
        lane_id: &str,
        standing: bool,
    ) -> LaneCloseObservation {
        use workbench_protocol::events::UiEvent;
        use workbench_protocol::namespaces::LanesEvent;

        let waiting_for = format!("{stage}: lane {lane_id:?} close standing={standing}");
        match self
            .until_or_resync(&waiting_for, |event| match event {
                UiEvent::Lanes(LanesEvent::LaneChanged { lane, .. })
                    if lane.lane_id.as_str() == lane_id
                        && lane.current_close.is_some() == standing =>
                {
                    Some(())
                }
                _ => None,
            })
            .await
        {
            WaitResult::Event(()) => LaneCloseObservation::Event,
            WaitResult::Resync {
                reason: workbench_protocol::events::ResyncReason::EpochChanged,
                start_cursor,
                resync_cursor,
                epoch_diagnostics,
                logged_reason: Some(logged_reason),
            } if logged_reason == "BodiesRewritten" => {
                let log = self
                    .epoch_log
                    .clone()
                    .expect("this lane client captures epoch invalidation diagnostics");
                let resumed = core.client().with_epoch_log(log);
                let started = resumed.subscription.started.clone();
                let cut = core.read_subscription_cut(&started);
                let thread_in_cut = cut.iter().any(|item| {
                    matches!(
                        item,
                        workbench_protocol::events::SnapshotItem::Thread(summary)
                            if summary.id.as_str() == thread && summary.lane
                    )
                });
                // Lane summaries are a separate read model from the generic subscription
                // snapshot; read the lane's current state after installing that new cut.
                let actual_standing = core.lane_detail(lane_id).summary.current_close.is_some();
                assert!(
                    thread_in_cut && actual_standing == standing,
                    "{waiting_for} was not present after client resync: \
                     start cursor {start_cursor:?}, resync cursor {resync_cursor:?}, \
                     snapshot cut {:?}, lane thread in cut={thread_in_cut}, \
                     actual close standing={actual_standing}; {epoch_diagnostics}",
                    started.high_water
                );
                self.subscription = resumed.subscription;
                LaneCloseObservation::ResyncSnapshot {
                    high_water: started.high_water,
                }
            }
            WaitResult::Resync {
                reason,
                start_cursor,
                resync_cursor,
                epoch_diagnostics,
                logged_reason,
            } => panic!(
                "{waiting_for} got unsupported resync {reason:?} with logged reason \
                 {logged_reason:?}; start cursor {start_cursor:?}, resync cursor \
                 {resync_cursor:?}; {epoch_diagnostics}"
            ),
        }
    }
}

enum LaneCloseObservation {
    Event,
    ResyncSnapshot {
        high_water: workbench_protocol::events::EventCursor,
    },
}

impl LaneCloseObservation {
    fn description(&self) -> String {
        match self {
            Self::Event => "LaneChanged event".into(),
            Self::ResyncSnapshot { high_water } => {
                format!("resync snapshot at {high_water:?}")
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_closed_lane_tells_every_client_the_close_is_gone() {
    let epoch_log = EpochLog::capture();
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "reopen-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    // All scope avoids a lane-specific subscribe racing an in-flight projection refresh.
    // The event volume in this test stays far below the subscription queue bound.
    let mut client = core.client().with_epoch_log(epoch_log);

    // A message through the conversation command.
    core.close_by_hand(&lane.lane_id, "close-1");
    let observed = client
        .lane_close(
            &core,
            lane.thread_id.as_str(),
            "after first manual close",
            &lane.lane_id,
            true,
        )
        .await;
    eprintln!(
        "first manual close confirmed through {}",
        observed.description()
    );
    let ReplyPayload::Command(_) = core.request(
        "reopen",
        RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(
            SendChat {
                project: core.project(),
                thread: ThreadId::new(&lane.thread_id).unwrap(),
                submission_id: SubmissionId::new("reopen-1").unwrap(),
                composer_role: ComposerRole::Orchestrator,
                text: "please continue the lane".into(),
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
    let observed = client
        .lane_close(
            &core,
            lane.thread_id.as_str(),
            "after conversation command",
            &lane.lane_id,
            false,
        )
        .await;
    eprintln!(
        "conversation command close removal confirmed through {}",
        observed.description()
    );
    assert!(
        core.lane_detail(&lane.lane_id)
            .summary
            .current_close
            .is_none()
    );

    // A message sent to the live root run itself is the same input.
    core.close_by_hand(&lane.lane_id, "close-2");
    let observed = client
        .lane_close(
            &core,
            lane.thread_id.as_str(),
            "after second manual close",
            &lane.lane_id,
            true,
        )
        .await;
    eprintln!(
        "second manual close confirmed through {}",
        observed.description()
    );
    core.boot
        .runtime
        .send_message(lane.root_run_id, "and once more".into())
        .unwrap();
    let observed = client
        .lane_close(
            &core,
            lane.thread_id.as_str(),
            "after direct runtime input",
            &lane.lane_id,
            false,
        )
        .await;
    eprintln!(
        "direct runtime input close removal confirmed through {}",
        observed.description()
    );
    core.boot.shutdown().await.unwrap();
}

impl Core {
    /// Waits until no delivery attempt is in flight. A pause refuses every new one (it answers
    /// `Busy` before taking a destination flight, so it is no attempt), and `drained` returns
    /// once the permits of the attempts already running are released.
    async fn quiesce_deliveries(&self) {
        let gate = self.boot.runtime.producer_gate();
        let pause = gate.pause();
        gate.drained().await;
        assert!(gate.resume(pause));
    }

    /// One attempt of the destination, driven by the test after `quiesce_deliveries`, that is
    /// expected to fail. Nothing else can hold the flight then, so `Busy` is a failure of the
    /// test and is never retried.
    async fn drive_failing(&self, thread: &str) {
        match self.boot.runtime.drive_lane_deliveries(thread).await {
            Err(_) => {}
            Ok(outcome) => panic!("the attempt was expected to fail, not end in {outcome:?}"),
        }
    }

    fn sql(&self, sql: &str) {
        rusqlite::Connection::open(&self.boot.composition.storage.db_path)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    /// The thread summaries of a client that subscribes now, from the snapshot it starts with.
    fn thread_summaries(&self) -> Vec<workbench_protocol::views::ThreadSummary> {
        let started = self.client().subscription.started.clone();
        self.read_subscription_cut(&started)
            .into_iter()
            .filter_map(|item| match item {
                workbench_protocol::events::SnapshotItem::Thread(summary) => Some(summary),
                _ => None,
            })
            .collect()
    }
}

impl Client {
    async fn thread_stalled(&mut self, thread: &str, stalled: bool) {
        let waiting_for = format!("thread {thread:?} to be stalled={stalled}");
        self.until(&waiting_for, |event| match event {
            workbench_protocol::events::UiEvent::Workspace(
                workbench_protocol::namespaces::workspace::WorkspaceEvent::ThreadChanged {
                    thread: changed,
                },
            ) if changed.id.as_str() == thread && changed.lane_delivery_scan_stalled == stalled => {
                Some(())
            }
            _ => None,
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_destination_whose_claims_keep_failing_is_stalled_for_every_client_until_it_recovers() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "stalled-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    core.finish(lead).await;
    let mut watcher = core.client();

    // Only the lead's claim fails; the lane thread's own destination is untouched.
    core.sql(
        "CREATE TRIGGER fail_lead_claim BEFORE INSERT ON lane_delivery_destinations \
         WHEN NEW.thread_id = 'lead' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );
    core.script(
        lane.root_run_id,
        tool(
            "report",
            "lane_report",
            serde_json::json!({"status":"ready","summary":REPORT,"artifact_refs":[{"kind":"path","path":"artifact:one"}]}),
        ),
        "report the milestone",
    );
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    // The runtime's own triggers (the report's commit) may have tried and failed already; the
    // three attempts below are the test's own, with none of them in flight.
    core.quiesce_deliveries().await;
    for _ in 0..3 {
        core.drive_failing(LEAD).await;
    }
    watcher.thread_stalled(LEAD, true).await;
    assert!(core.boot.runtime.lane_delivery_scan_stalled(LEAD));

    // A client that connects only now still sees it, on the lead and on no other thread.
    let summaries = core.thread_summaries();
    let stalled: Vec<_> = summaries
        .iter()
        .filter(|summary| summary.lane_delivery_scan_stalled)
        .map(|summary| summary.id.as_str())
        .collect();
    assert_eq!(stalled, [LEAD]);
    assert!(
        summaries
            .iter()
            .any(|summary| summary.id.as_str() == lane.thread_id)
    );
    // A client of the lead's thread alone starts with the flag in its own snapshot too.
    let started = core.client_of(LEAD).subscription.started.clone();
    assert!(
        core.read_subscription_cut(&started)
            .iter()
            .any(|item| matches!(
                item,
                workbench_protocol::events::SnapshotItem::Thread(summary)
                    if summary.id.as_str() == LEAD && summary.lane_delivery_scan_stalled
            ))
    );
    assert!(!core.saw(lead, REPORT), "nothing reached the lead's model");

    // The claim works again: the report is delivered and the stall ends everywhere.
    core.sql("DROP TRIGGER fail_lead_claim");
    core.quiesce_deliveries().await;
    assert!(matches!(
        core.boot.runtime.drive_lane_deliveries(LEAD).await.unwrap(),
        LaneDeliveryOutcome::Delivered { notifications } if notifications >= 1
    ));
    watcher.thread_stalled(LEAD, false).await;
    assert!(!core.boot.runtime.lane_delivery_scan_stalled(LEAD));
    assert!(
        core.thread_summaries()
            .iter()
            .all(|summary| !summary.lane_delivery_scan_stalled)
    );
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    assert!(core.saw(lead, REPORT), "the stalled report was delivered");
    core.boot.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stall_is_reported_beside_a_stored_row_that_does_not_decode() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "stalled-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    core.finish(lead).await;
    // A saved run of the lead's thread whose name is a BLOB. No client has seen it, and
    // reading its summary fails; that must not take the other threads' state with it.
    core.sql(&format!(
        "INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,terminal_phase,\
         restorable,updated_at_ns) VALUES('damaged-run','worker',x'ff00fe','{{}}','[]','done',0,0); \
         INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth) \
         VALUES('damaged-run','{LEAD}','damaged-run',0);"
    ));
    let mut watcher = core.client();

    core.sql(
        "CREATE TRIGGER fail_lead_claim BEFORE INSERT ON lane_delivery_destinations \
         WHEN NEW.thread_id = 'lead' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );
    core.script(
        lane.root_run_id,
        tool(
            "report",
            "lane_report",
            serde_json::json!({"status":"ready","summary":REPORT,"artifact_refs":[{"kind":"path","path":"artifact:one"}]}),
        ),
        "report the milestone",
    );
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    core.quiesce_deliveries().await;
    for _ in 0..3 {
        core.drive_failing(LEAD).await;
    }

    // The client that was already connected sees the stall, and so does one that connects now.
    watcher.thread_stalled(LEAD, true).await;
    let stalled: Vec<_> = core
        .thread_summaries()
        .iter()
        .filter(|summary| summary.lane_delivery_scan_stalled)
        .map(|summary| summary.id.as_str().to_owned())
        .collect();
    assert_eq!(stalled, [LEAD]);
    core.boot.shutdown().await.unwrap();
}
