//! A runtime over a real store whose every model turn is answered by the test, for what
//! `ask_user` stores about the sources that woke a root.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use event_bus::{
    AgentRunPhase, EventBus, EventKind, LaneReportInput, LaneReportProducer, LaneStatus,
    LifecycleEvent,
};
use providers::{ContentBlock, Message, ToolResultContent};
use serde_json::{Value, json};
use storage::lane_delivery::LaneDeliveryNack;
use storage::question_refs::{QuestionRefOrigin, QuestionRefTarget, WakeSummary};
use tokio::sync::{mpsc, oneshot};

use crate::lane_delivery::{
    LaneDeliveryHost, LaneDeliveryOutcome, LaneDeliveryTarget, ReminderThread,
};
use crate::{AgentRuntime, Role, RunConfig, RunId, RunStore};

pub(crate) const THREAD: &str = "delivery-lead";
pub(crate) const START_NS: i64 = 1_000_000_000_000;

/// One model request, held until the test answers it.
pub(crate) struct Turn {
    pub(crate) run: RunId,
    pub(crate) messages: Vec<Message>,
    reply: oneshot::Sender<Result<providers::ChatResponse, String>>,
}

impl Turn {
    fn answer(self, block: ContentBlock) {
        let finish_reason = if matches!(block, ContentBlock::ToolUse { .. }) {
            providers::FinishReason::ToolUse
        } else {
            providers::FinishReason::Stop
        };
        let _ = self.reply.send(Ok(providers::ChatResponse {
            message: Message {
                role: providers::Role::Assistant,
                content: vec![block],
            },
            finish_reason,
            usage: Default::default(),
            usage_reported: true,
        }));
    }

    pub(crate) fn text(self, text: &str) {
        self.answer(ContentBlock::Text { text: text.into() });
    }

    pub(crate) fn tool(self, id: &str, name: &str, input: Value) {
        self.answer(ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        });
    }

    /// Ends the run in Error, leaving its turn unfinished.
    pub(crate) fn fail(self) {
        let _ = self.reply.send(Err("injected provider rejection".into()));
    }
}

struct Scripted(mpsc::UnboundedSender<Turn>);

#[async_trait::async_trait]
impl crate::AgentModel for Scripted {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "wake".into()
    }
    async fn complete(
        &self,
        invocation: &crate::AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        let (reply, block) = oneshot::channel();
        let _ = self.0.send(Turn {
            run: invocation.run_id.parse().expect("run ID"),
            messages: messages.to_vec(),
            reply,
        });
        match block.await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(reason)) => Err(crate::RuntimeError::Model { reason }),
            // The test dropped the turn: the run stays in it for good.
            Err(_) => std::future::pending().await,
        }
    }
}

/// The delivery host of the lead's thread: it wakes a finished lead the way the product does
/// and answers for reminders on a clock the test sets.
pub(crate) struct Host {
    target: LaneDeliveryTarget,
    writer: storage::StorageHandle,
    pub(crate) now: AtomicI64,
}

impl LaneDeliveryHost for Host {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        (thread == THREAD)
            .then(|| self.target.clone())
            .ok_or(LaneDeliveryNack::UnknownThread)
    }
    fn reminder_thread(&self, thread: &str, _: bool) -> Result<ReminderThread, LaneDeliveryNack> {
        if thread != THREAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(ReminderThread {
            project_id: "project".into(),
            archived: false,
            owner: self.target.owner(),
            fence: self.writer.observe_reminder_archive().unwrap(),
            lease: None,
        })
    }
    fn now_ns(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
    fn host_zone(&self) -> Option<String> {
        Some("UTC".into())
    }
}

/// What a group stores about its refs and wake sources.
#[derive(Debug, PartialEq)]
pub(crate) struct Stored {
    pub(crate) refs: Vec<(QuestionRefOrigin, QuestionRefTarget)>,
    pub(crate) summary: Option<WakeSummary>,
}

impl Stored {
    pub(crate) fn counts(&self) -> (u32, u32, bool, bool) {
        let summary = self.summary.expect("a wake summary");
        (
            summary.omitted,
            summary.total,
            summary.overflow,
            summary.incomplete,
        )
    }
}

pub(crate) fn run_target(run: RunId) -> QuestionRefTarget {
    QuestionRefTarget::Run {
        run_id: run.to_string(),
    }
}

pub(crate) fn report_target(lane: &crate::lanes::LaneOpened, seq: u64) -> QuestionRefTarget {
    QuestionRefTarget::LaneReport {
        lane_id: lane.lane_id.clone(),
        seq,
    }
}

pub(crate) fn authority() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        conversation: true,
        ..Default::default()
    }
}

/// `ask_user` input with one question per flag, blocking or not.
pub(crate) fn ask_input(blocking: &[bool]) -> Value {
    json!({"title": "choose", "questions": blocking.iter().enumerate().map(|(n, blocking)| json!({
        "heading": format!("question {n}"), "body": "which one?", "blocking": blocking
    })).collect::<Vec<_>>()})
}

/// The last result of the call `id` in `messages`: whether it failed and its text.
pub(crate) fn result_of(messages: &[Message], id: &str) -> (bool, String) {
    messages
        .iter()
        .rev()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if tool_call_id == id => Some((
                *is_error,
                content
                    .iter()
                    .filter_map(|part| match part {
                        ToolResultContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect(),
            )),
            _ => None,
        })
        .expect("the call has a result")
}

/// The text blocks of `messages` that hold `needle`.
pub(crate) fn texts_holding(messages: &[Message], needle: &str) -> usize {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, ContentBlock::Text { text } if text.contains(needle)))
        .count()
}

pub(crate) struct Harness {
    pub(crate) runtime: AgentRuntime,
    pub(crate) storage: storage::Storage,
    pub(crate) config: storage::StorageConfig,
    pub(crate) events: event_bus::EventReceiver,
    pub(crate) host: Option<Arc<Host>>,
    model: mpsc::UnboundedSender<Turn>,
    turns: mpsc::UnboundedReceiver<Turn>,
    /// Turns of other runs than the one a test waited for.
    stash: VecDeque<Turn>,
    /// Every request seen, in order.
    pub(crate) log: Mutex<Vec<(RunId, Vec<Message>)>>,
    wake_seam: Option<(bool, usize)>,
    /// Cores a restart left behind; their held runs stay held.
    left: Vec<AgentRuntime>,
    calls: u32,
    _dir: test_socket_dir::SplitDir,
}

impl Harness {
    pub(crate) fn new() -> Self {
        Self::with_seam(None)
    }

    pub(crate) fn with_seam(wake_seam: Option<(bool, usize)>) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let config = storage::StorageConfig {
            db_path: dir.path().join("wake.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let (model, turns) = mpsc::unbounded_channel();
        let (runtime, events) = Self::core(&config, &storage, model.clone(), wake_seam);
        Self {
            runtime,
            storage,
            config,
            events,
            host: None,
            model,
            turns,
            stash: VecDeque::new(),
            log: Default::default(),
            wake_seam,
            left: Vec::new(),
            calls: 0,
            _dir: dir,
        }
    }

    fn core(
        config: &storage::StorageConfig,
        storage: &storage::Storage,
        model: mpsc::UnboundedSender<Turn>,
        wake_seam: Option<(bool, usize)>,
    ) -> (AgentRuntime, event_bus::EventReceiver) {
        let bus = Arc::new(EventBus::new(16384));
        let events = bus.subscribe();
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(Scripted(model)),
        )
        .with_run_store(RunStore::open(config, storage.handle()).unwrap());
        if let Some((enabled, cap)) = wake_seam {
            runtime.set_wake_capture_for_test(enabled, cap);
        }
        (runtime, events)
    }

    /// A second core over the same store, with nothing of the first one's memory.
    pub(crate) fn restart(&mut self) {
        let (runtime, events) = Self::core(
            &self.config,
            &self.storage,
            self.model.clone(),
            self.wake_seam,
        );
        self.left
            .push(std::mem::replace(&mut self.runtime, runtime));
        self.events = events;
        if let Some(host) = self.host.clone() {
            self.bind(host);
        }
    }

    /// Binds the delivery host without its background retry task: every attempt of a test is
    /// one it makes itself.
    fn bind(&self, host: Arc<Host>) {
        if let Some(task) = self.runtime.bind_lane_delivery_host(host) {
            task.abort();
        }
    }

    /// The next request of `run`; requests of other runs are kept for their turn.
    pub(crate) async fn turn(&mut self, run: RunId) -> Turn {
        let turn = match self.stash.iter().position(|turn| turn.run == run) {
            Some(at) => self.stash.remove(at).expect("stashed turn"),
            None => loop {
                let turn = self.turns.recv().await.expect("the model is alive");
                if turn.run == run {
                    break turn;
                }
                self.stash.push_back(turn);
            },
        };
        self.log
            .lock()
            .unwrap()
            .push((turn.run, turn.messages.clone()));
        turn
    }

    /// The next request of any run but `other`.
    pub(crate) async fn child_turn(&mut self, other: RunId) -> Turn {
        let turn = match self.stash.iter().position(|turn| turn.run != other) {
            Some(at) => self.stash.remove(at).expect("stashed turn"),
            None => loop {
                let turn = self.turns.recv().await.expect("the model is alive");
                if turn.run != other {
                    break turn;
                }
                self.stash.push_back(turn);
            },
        };
        self.log
            .lock()
            .unwrap()
            .push((turn.run, turn.messages.clone()));
        turn
    }

    /// How many [`Self::call`]s were made.
    pub(crate) fn calls(&self) -> u32 {
        self.calls
    }

    /// Answers every question of the group as the user.
    pub(crate) fn answer(&self, group: &str) {
        let answers: Vec<_> = self
            .runtime
            .user_question_group(group)
            .unwrap()
            .expect("a stored group")
            .into_iter()
            .map(|question| storage::GroupAnswerItem {
                question_id: question.id,
                answer: "that one".into(),
                expected_routing_revision: None,
            })
            .collect();
        self.runtime
            .answer_user_question_group_from_host(group, &answers)
            .unwrap();
    }

    /// Whether `run` has a request that no one has taken.
    pub(crate) fn has_request(&mut self, run: RunId) -> bool {
        while let Ok(turn) = self.turns.try_recv() {
            self.stash.push_back(turn);
        }
        self.stash.iter().any(|turn| turn.run == run)
    }

    /// The next phase `run` publishes that is `expected` or terminal.
    pub(crate) async fn phase(&mut self, run: RunId, expected: AgentRunPhase) {
        let reached = loop {
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
                self.events.recv().await.unwrap().kind
                && run_id == run.to_string()
                && (to == expected
                    || matches!(
                        to,
                        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                    ))
            {
                break to;
            }
        };
        assert_eq!(reached, expected);
    }

    /// Ends the turn and waits for the run to idle.
    pub(crate) async fn idle(&mut self, turn: Turn) {
        let run = turn.run;
        // The run is in this turn, so only what it publishes from here on counts.
        self.events.drain_pending_snapshot();
        turn.text("idle");
        self.phase(run, AgentRunPhase::Waiting).await;
    }

    pub(crate) fn send(&self, run: RunId, text: &str) {
        self.runtime.send_message(run, text.into()).unwrap();
    }

    /// Sends `text` to an idle run and returns the request it makes.
    pub(crate) async fn prompt(&mut self, run: RunId, text: &str) -> Turn {
        self.send(run, text);
        self.turn(run).await
    }

    /// Answers the turn with one tool call and returns the next request, with what the call
    /// returned and whether it failed.
    pub(crate) async fn call(
        &mut self,
        turn: Turn,
        name: &str,
        input: Value,
    ) -> (Turn, bool, String) {
        self.calls += 1;
        let id = format!("call-{}", self.calls);
        let run = turn.run;
        turn.tool(&id, name, input);
        let next = self.turn(run).await;
        let (failed, output) = result_of(&next.messages, &id);
        (next, failed, output)
    }

    /// [`Self::call`] of a tool that has to succeed.
    pub(crate) async fn ok(&mut self, turn: Turn, name: &str, input: Value) -> (Turn, Value) {
        let (next, failed, output) = self.call(turn, name, input).await;
        assert!(!failed, "{name}: {output}");
        let value = serde_json::from_str(&output).unwrap_or(Value::String(output));
        (next, value)
    }

    /// Asks one non-blocking question and returns the group ID.
    pub(crate) async fn ask(&mut self, turn: Turn) -> (Turn, String) {
        self.ask_with(turn, ask_input(&[false])).await
    }

    pub(crate) async fn ask_with(&mut self, turn: Turn, input: Value) -> (Turn, String) {
        let (next, output) = self.ok(turn, "ask_user", input).await;
        let group = output["group_id"].as_str().expect("a created group").into();
        (next, group)
    }

    pub(crate) fn stored(&self, group: &str) -> Stored {
        let db = storage::Database::open(&self.config).unwrap();
        let refs = db.question_group_refs(group).unwrap();
        assert_eq!((refs.skipped, refs.beyond), (0, false));
        assert_eq!(
            refs.refs.iter().map(|r| r.position).collect::<Vec<_>>(),
            (0..refs.refs.len() as u32).collect::<Vec<_>>()
        );
        let summary = db.question_wake_summary(group).unwrap();
        assert_eq!(summary.skipped, 0);
        Stored {
            refs: refs
                .refs
                .into_iter()
                .map(|entry| (entry.origin, entry.target))
                .collect(),
            summary: summary.value,
        }
    }

    /// The lead conversation on [`THREAD`], with its first request.
    pub(crate) async fn lead(&mut self) -> (RunId, Turn) {
        let lead = self
            .runtime
            .delegate_chat(THREAD, Role::Orchestrator, "coordinate".into(), authority())
            .unwrap();
        self.sql(&format!(
            "INSERT OR IGNORE INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES ('{THREAD}',0,1,1,'runtime')"
        ));
        let host = Arc::new(Host {
            target: LaneDeliveryTarget {
                root_run_id: lead,
                generation: 1,
                authority: authority(),
            },
            writer: self.storage.handle(),
            now: AtomicI64::new(START_NS),
        });
        self.bind(host.clone());
        self.host = Some(host);
        let turn = self.turn(lead).await;
        (lead, turn)
    }

    /// The lead, idle after its first turn.
    pub(crate) async fn idle_lead(&mut self) -> RunId {
        let (lead, turn) = self.lead().await;
        self.idle(turn).await;
        lead
    }

    /// An attached lane of `lead` whose root idles after its first turn.
    pub(crate) async fn lane(&mut self, lead: RunId, key: &str) -> crate::lanes::LaneOpened {
        let lane = self
            .runtime
            .open_lane(
                lead,
                key,
                event_bus::LaneBrief {
                    verification_requirements: Default::default(),
                    objective: key.into(),
                    inputs: vec![],
                    deliverables: vec![],
                    acceptance_criteria: vec!["review".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: event_bus::LanePolicy::Attached,
                },
            )
            .unwrap();
        let turn = self.turn(lane.root_run_id).await;
        self.idle(turn).await;
        lane
    }

    /// One committed report of the lane, not yet delivered; returns its sequence.
    pub(crate) fn report(&self, lane: &crate::lanes::LaneOpened, status: LaneStatus) -> u64 {
        let report = self
            .storage
            .handle()
            .append_lane_report_with_delivery(
                lane.lane_id.clone(),
                1,
                LaneReportInput {
                    status,
                    summary: format!("report of {}", lane.lane_id),
                    artifact_refs: vec![],
                    artifact_revision: None,
                    failure_episode: (status == LaneStatus::Failed).then(|| "episode".into()),
                    needs_human: false,
                    question_refs: vec![],
                    reason_code: None,
                    producer: LaneReportProducer::LaneAgent,
                },
                100,
            )
            .unwrap()
            .report;
        self.runtime.record_lane_report_progress(&report).unwrap();
        report.report_seq
    }

    /// One delivery attempt of the lead's thread; it returns once a live lead has taken it.
    pub(crate) async fn drive(&self) -> LaneDeliveryOutcome {
        self.runtime.drive_lane_deliveries(THREAD).await.unwrap()
    }

    /// Offers a claim to a lead that is in a turn: it is pending once this returns, and the
    /// handle completes when the lead takes it.
    pub(crate) async fn offer(&self) -> tokio::task::JoinHandle<LaneDeliveryOutcome> {
        let mut offered = self.runtime.shared.lanes.delivery.version.subscribe();
        let runtime = self.runtime.clone();
        let drive =
            tokio::spawn(async move { runtime.drive_lane_deliveries(THREAD).await.unwrap() });
        offered.changed().await.unwrap();
        drive
    }

    pub(crate) fn sql(&self, sql: &str) {
        rusqlite::Connection::open(&self.config.db_path)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    pub(crate) fn column(&self, sql: &str) -> Vec<String> {
        let db = rusqlite::Connection::open(&self.config.db_path).unwrap();
        let mut statement = db.prepare(sql).unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}
