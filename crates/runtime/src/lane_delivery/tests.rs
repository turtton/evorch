use super::*;
use crate::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use event_bus::{EventBus, EventKind, LifecycleEvent};
use providers::{ContentBlock, Message, ToolSpec};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
tokio::task_local! {
    pub(super) static BEFORE_QUEUE: Arc<tokio::sync::Barrier>;
    pub(super) static AFTER_RECEIPT_BARRIER: Arc<tokio::sync::Barrier>;
    pub(super) static AFTER_RECEIPT: std::cell::RefCell<Option<Box<dyn FnOnce()>>>;
}
mod automatic_wake_stop;
mod binding;
mod chat_resume;
mod close_withdrawal;
thread_local! {
    pub(super) static BEFORE_STOP_CAS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}
mod cancelled_questions;
#[cfg(unix)]
mod cloud_recovery;
mod discord_candidates;
mod finished_wake;
mod github_candidates;
mod github_replies;
mod harness;
pub(super) mod integration;
mod lease;
mod management;
mod monitor;
mod move_lane;
mod presented;
mod questions;
mod reminder_tools;
mod scratch;
mod sdk_finished;
mod setup_required;
mod stalled;
mod stop_before_ack;
mod typed_refs;
mod undeliverable_instruction;
mod unreadable_report;
mod wake;
mod withdrawn;

fn observe_gate(f: &Fixture, run: RunId) -> impl FnOnce(&Fixture, &str) {
    use crate::compaction::sdk_stopped::RECORD;
    use providers::provider::claude_agent_sdk::StoppedBoundary;
    let requests = move |f: &Fixture| {
        let id = run.to_string();
        f.model
            .tool_names
            .lock()
            .unwrap()
            .iter()
            .filter(|(owner, _)| owner == &id)
            .count()
    };
    let sent = requests(f);
    let db = storage::Database::open(&f.config).unwrap();
    let before = db.run_context(&run.to_string()).unwrap().unwrap();
    let old: Vec<Message> = serde_json::from_str(&before.messages_json).unwrap();
    assert_eq!(old.last().unwrap().role, providers::Role::Assistant);
    let old_cut = old
        .iter()
        .filter(|message| message.role != providers::Role::System)
        .count();
    let (send, mut observed) = tokio::sync::mpsc::unbounded_channel();
    // Sample storage at the recovery gate itself, not after finalization.
    RECORD.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |id| {
            if id != run.to_string() {
                return Ok(None);
            }
            let saved = db.run_context(id).unwrap().unwrap();
            send.send(serde_json::from_str::<Vec<Message>>(&saved.messages_json).unwrap())
                .unwrap();
            Ok(Some(StoppedBoundary {
                boundary_id: "inbound".into(),
                checkpoint: "ckpt-inbound".into(),
                cut: old_cut,
                refusal: None,
            }))
        }))
    });
    move |f, expected| {
        RECORD.with(|slot| *slot.borrow_mut() = None);
        let saved = observed.try_recv().unwrap();
        assert_eq!(saved[..old.len()], old);
        assert_eq!(saved.len(), old.len() + 1);
        assert_eq!(saved.last().unwrap().role, providers::Role::User);
        assert!(
            matches!(&saved.last().unwrap().content[..], [ContentBlock::Text { text }] if text.contains(expected))
        );
        assert_eq!(requests(f), sent);
    }
}

#[tokio::test]
async fn inbound_lane_is_persisted_before_stopped_boundary_recovery() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "inbound").await;
    f.runtime.cancel(lead).unwrap();
    f.runtime.wait(lead).await.unwrap();
    let check = observe_gate(&f, lead);
    f.report(&lane, Some(1), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Error);
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
    check(&f, &lane.lane_id);
}

#[tokio::test]
async fn inbound_child_trigger_is_persisted_before_stopped_boundary_recovery() {
    let mut f = Fixture::new();
    let (parent, _) = f.lead().await;
    let child = f
        .runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    assert_eq!(f.runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let check = observe_gate(&f, child);
    f.runtime
        .send_agent_message(
            parent,
            child,
            event_bus::AgentMessageKind::Send,
            "inbound trigger",
            None,
        )
        .unwrap();
    assert_eq!(f.runtime.wait(child).await.unwrap(), AgentRunPhase::Error);
    check(&f, "inbound trigger");
}

#[tokio::test]
async fn delayed_report_hook_cannot_reset_newer_progress_or_wake_count() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "delayed-progress").await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    let old_report = f
        .storage
        .handle()
        .lane_reports(&lane.lane_id, 0, 1)
        .unwrap()
        .reports[0]
        .clone();
    f.report(&lane, Some(2), LaneStatus::Ready);
    let current = f
        .storage
        .handle()
        .lane_wake_guard(lane.lane_id.clone())
        .unwrap();
    let counted = f
        .storage
        .handle()
        .update_lane_wake_guard(
            lane.lane_id.clone(),
            current.revision,
            LaneGuardSignal::WakeBatch {
                batch_id: "after-new-artifact".into(),
            },
        )
        .unwrap();
    assert_eq!(counted.no_progress_batches, 1);
    f.runtime.record_lane_report_progress(&old_report).unwrap();
    assert_eq!(
        f.storage.handle().lane_wake_guard(lane.lane_id).unwrap(),
        counted
    );
}

#[derive(Default)]
struct Model {
    finish: AtomicBool,
    fail_next: AtomicBool,
    admission_required: AtomicBool,
    admits: AtomicUsize,
    fail_admission_next: AtomicBool,
    /// Runs whose admission is refused because their provider is not set up.
    refuse_setup: Mutex<HashSet<String>>,
    setup_refusals: AtomicUsize,
    /// Runs whose continuation the router sends to the SDK backend.
    sdk_runs: Mutex<HashSet<String>>,
    /// Runs whose continuation cannot be routed at all.
    route_errors: Mutex<HashSet<String>>,
    /// The run of every admission, in order.
    admitted: Mutex<Vec<String>>,
    fail_after: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// The next main call signals the first half once, and withdraws unsent when the second
    /// is released.
    withdraw_next: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    block_next: AtomicBool,
    hold_admission: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// The next model call signals `blocked` and answers only once this is released.
    hold_next: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    blocked: tokio::sync::Notify,
    requests: Mutex<Vec<Vec<Message>>>,
    tool_names: Mutex<Vec<(String, Vec<String>)>>,
    next_tools: Mutex<HashMap<String, ContentBlock>>,
}
#[async_trait::async_trait]
impl AgentModel for Model {
    fn requires_admission(&self) -> bool {
        self.admission_required.load(Ordering::SeqCst)
    }
    async fn admit(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
    ) -> Result<(), RuntimeError> {
        self.admits.fetch_add(1, Ordering::SeqCst);
        self.admitted
            .lock()
            .unwrap()
            .push(invocation.run_id.clone());
        if self
            .refuse_setup
            .lock()
            .unwrap()
            .contains(&invocation.run_id)
        {
            self.setup_refusals.fetch_add(1, Ordering::SeqCst);
            return Err(RuntimeError::SetupRequired {
                profile: "claude".into(),
                reason: "claude is not set up".into(),
            });
        }
        let hold = self.hold_admission.lock().unwrap().take();
        if let Some(release) = hold {
            release.await.expect("admission release");
        }
        if self.fail_admission_next.swap(false, Ordering::SeqCst) {
            Err(RuntimeError::Model {
                reason: "injected transient restore admission failure".into(),
            })
        } else {
            Ok(())
        }
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }
    async fn complete_streaming_with_replay_reserved(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &EventBus,
        replay: &crate::ResponsesReplayState,
        reservation: Option<crate::ProviderReservation>,
        _: Option<&crate::SdkFirstRequest>,
        call: &crate::MainCall,
    ) -> Result<providers::ChatResponse, RuntimeError> {
        drop(reservation);
        let withdraw = self.withdraw_next.lock().unwrap().take();
        if let Some((entered, release)) = withdraw {
            entered.send(()).expect("withdrawal observer");
            release.await.expect("withdrawal release");
            call.send.mark_unsent();
            return Err(RuntimeError::ResidentWithdrawn);
        }
        self.complete_streaming_with_replay(invocation, role, messages, tools, bus, replay)
            .await
    }
    fn continuation_uses_sdk(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        _: &[crate::RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        if self
            .route_errors
            .lock()
            .unwrap()
            .contains(&invocation.run_id)
        {
            return Err(RuntimeError::Model {
                reason: "injected routing failure".into(),
            });
        }
        Ok(self.sdk_runs.lock().unwrap().contains(&invocation.run_id))
    }
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        specs: &[ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.tool_names.lock().unwrap().push((
            invocation.run_id.clone(),
            specs.iter().map(|spec| spec.name.clone()).collect(),
        ));
        if self.block_next.swap(false, Ordering::SeqCst) {
            self.blocked.notify_one();
            std::future::pending::<()>().await;
        }
        if self.fail_next.swap(false, Ordering::SeqCst) {
            let release = self.fail_after.lock().unwrap().take();
            if let Some(release) = release {
                release.await.expect("fault injection release");
            }
            return Err(RuntimeError::Model {
                reason: "injected pre-send provider rejection".into(),
            });
        }
        self.requests.lock().unwrap().push(messages.to_vec());
        let held = self.hold_next.lock().unwrap().take();
        if let Some(release) = held {
            self.blocked.notify_one();
            release.await.expect("model release");
        }
        let scripted = self.next_tools.lock().unwrap().remove(&invocation.run_id);
        let finish = self.finish.load(Ordering::SeqCst);
        let tool_use = finish || scripted.is_some();
        Ok(providers::ChatResponse {
            message: Message {
                role: providers::Role::Assistant,
                content: if let Some(tool) = scripted {
                    vec![tool]
                } else if finish {
                    vec![ContentBlock::ToolUse {
                        id: format!("finish-{}", messages.len()),
                        name: "finish".into(),
                        input: serde_json::json!({"result":"complete"}),
                    }]
                } else {
                    vec![ContentBlock::Text {
                        text: "idle".into(),
                    }]
                },
            },
            finish_reason: if tool_use {
                providers::FinishReason::ToolUse
            } else {
                providers::FinishReason::Stop
            },
            usage: Default::default(),
            usage_reported: true,
        })
    }
}
struct Host {
    target: LaneDeliveryTarget,
    now: AtomicI64,
    restores: AtomicUsize,
    fail: AtomicBool,
    stop: AtomicBool,
    deny: Mutex<Option<LaneDeliveryNack>>,
}
impl LaneDeliveryHost for Host {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        if let Some(reason) = *self.deny.lock().unwrap() {
            return Err(reason);
        }
        if thread != "delivery-lead" {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(self.target.clone())
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        self.restores.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(LaneDeliveryNack::RestoreFailed);
        }
        if self.stop.swap(false, Ordering::SeqCst) {
            runtime
                .stop(target.root_run_id, crate::StopScope::SelfOnly)
                .unwrap();
            return Err(LaneDeliveryNack::Stopped);
        }
        runtime
            .wake_chat(target.root_run_id, target.authority.clone())
            .map(|_| ())
            .map_err(|error| {
                eprintln!("restore failed: {error}");
                LaneDeliveryNack::RestoreFailed
            })
    }
    fn now_ns(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}
struct Fixture {
    runtime: AgentRuntime,
    storage: storage::Storage,
    config: storage::StorageConfig,
    model: Arc<Model>,
    events: event_bus::EventReceiver,
    _dir: test_socket_dir::SplitDir,
}
impl Fixture {
    fn new() -> Self {
        Self::with_executor(tools::ToolExecutor::new)
    }
    fn with_executor(executor: fn(Arc<EventBus>) -> tools::ToolExecutor) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let config = storage::StorageConfig {
            db_path: dir.path().join("delivery.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let model = Arc::new(Model::default());
        let bus = Arc::new(EventBus::new(16384));
        let events = bus.subscribe();
        let runtime = AgentRuntime::new(bus.clone(), Arc::new(executor(bus)), model.clone())
            .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        Self {
            runtime,
            storage,
            config,
            model,
            events,
            _dir: dir,
        }
    }
    async fn phase(&mut self, id: RunId, expected: AgentRunPhase) {
        loop {
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) = self.events.recv().await.unwrap().kind
                && run_id == id.to_string()
            {
                assert_ne!(to, AgentRunPhase::Error, "{reason:?}");
                if to == expected {
                    return;
                }
            }
        }
    }
    async fn lead(&mut self) -> (RunId, Arc<Host>) {
        self.lead_with_memory(None).await
    }
    /// A root conversation Worker on the lead's thread, with the authority the host gives a
    /// plain chat root.
    async fn worker_root(&mut self) -> (RunId, Arc<Host>) {
        let authority = RunConfig {
            interactive: true,
            keep_alive: true,
            conversation: true,
            category: Some(config::agent_categories::CategoryId::Conversation.to_string()),
            ..Default::default()
        };
        let root = self
            .runtime
            .delegate_chat(
                "delivery-lead",
                Role::Worker,
                "work".into(),
                authority.clone(),
            )
            .unwrap();
        self.phase(root, AgentRunPhase::Waiting).await;
        let host = Arc::new(Host {
            target: LaneDeliveryTarget {
                root_run_id: root,
                generation: 1,
                authority,
            },
            now: AtomicI64::new(100),
            restores: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            deny: Mutex::new(None),
        });
        *self.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
        (root, host)
    }
    async fn lead_with_memory(
        &mut self,
        memory: Option<crate::memory::MemoryBoundary>,
    ) -> (RunId, Arc<Host>) {
        let authority = RunConfig {
            interactive: true,
            keep_alive: true,
            conversation: true,
            memory,
            ..Default::default()
        };
        let lead = self
            .runtime
            .delegate_chat(
                "delivery-lead",
                Role::Orchestrator,
                "coordinate".into(),
                authority.clone(),
            )
            .unwrap();
        self.phase(lead, AgentRunPhase::Waiting).await;
        let host = Arc::new(Host {
            target: LaneDeliveryTarget {
                root_run_id: lead,
                generation: 1,
                authority,
            },
            now: AtomicI64::new(100),
            restores: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            deny: Mutex::new(None),
        });
        // Explicit drives are completion barriers; no background expiry timer is needed.
        *self.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
        (lead, host)
    }
    async fn lane(&mut self, lead: RunId, key: &str) -> crate::lanes::LaneOpened {
        let lane = self
            .runtime
            .open_lane(
                lead,
                key,
                event_bus::LaneBrief {
                    verification_requirements: Default::default(),
                    objective: key.into(),
                    inputs: vec![],
                    deliverables: vec!["artifact".into()],
                    acceptance_criteria: vec!["review".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: event_bus::LanePolicy::Attached,
                },
            )
            .unwrap();
        self.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
        lane
    }
    async fn finish(&self, lead: RunId) {
        self.model.finish.store(true, Ordering::SeqCst);
        self.runtime
            .send_message(lead, "finish independently".into())
            .unwrap();
        self.runtime.wait(lead).await.unwrap();
        assert_eq!(
            self.runtime.inspect_agent(lead).unwrap().phase,
            AgentRunPhase::Done
        )
    }
    fn report(&self, lane: &crate::lanes::LaneOpened, rev: Option<u32>, status: LaneStatus) {
        let report = self
            .storage
            .handle()
            .append_lane_report_with_delivery(
                lane.lane_id.clone(),
                1,
                event_bus::LaneReportInput {
                    status,
                    summary: "artifact details".repeat(60),
                    artifact_refs: vec![event_bus::LaneArtifactRef::Path {
                        path: "artifact:result".into(),
                    }],
                    artifact_revision: rev
                        .map(|r| event_bus::lane::ArtifactRevision::CommitSha(format!("{r:040x}"))),
                    failure_episode: None,
                    needs_human: false,
                    question_refs: vec![],
                    reason_code: None,
                    producer: event_bus::LaneReportProducer::LaneAgent,
                },
                100,
            )
            .unwrap()
            .report;
        self.runtime.record_lane_report_progress(&report).unwrap()
    }
    fn question_nonce(lane: &crate::lanes::LaneOpened, n: u32) -> String {
        format!("{}{n}", lane.lane_id)
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect()
    }
    /// The ID of the question [`Self::question`] makes for `lane` and `n`.
    fn question_id(lane: &crate::lanes::LaneOpened, n: u32) -> String {
        event_bus::UserQuestion::id_for(&Self::question_nonce(lane, n), 0)
    }
    /// The group of the question [`Self::question`] makes for `lane` and `n`.
    fn question_group(lane: &crate::lanes::LaneOpened, n: u32) -> String {
        event_bus::UserQuestion::group_id_for(&Self::question_nonce(lane, n))
    }
    fn question(&self, lane: &crate::lanes::LaneOpened, n: u32) {
        let nonce = Self::question_nonce(lane, n);
        let q = event_bus::UserQuestion::new_single(
            &nonce,
            &lane.root_run_id.to_string(),
            &lane.root_run_id.to_string(),
            "lane",
            "scope?",
            vec![],
            true,
        );
        self.storage
            .handle()
            .create_lane_question(
                lane.lane_id.clone(),
                q,
                event_bus::lane::QuestionRequester {
                    run_id: lane.root_run_id.to_string(),
                    root_run_id: lane.root_run_id.to_string(),
                    thread_id: lane.thread_id.clone(),
                },
                LaneDeliveryBinding::Bound,
                100,
            )
            .unwrap();
    }
    /// One `ask_user` call of `count` questions by the lane, addressed to its lead; returns
    /// the group ID.
    fn ask_group(&self, lane: &crate::lanes::LaneOpened, n: u32, count: u32) -> String {
        let nonce = Self::question_nonce(lane, n);
        let run = lane.root_run_id.to_string();
        let group = event_bus::UserQuestion::new_group(
            &nonce,
            &run,
            &run,
            "lane",
            "scope",
            0,
            (0..count)
                .map(|i| event_bus::QuestionPrompt {
                    heading: format!("scope {i}"),
                    body: "scope?".into(),
                    options: vec![],
                    blocking: true,
                })
                .collect(),
        );
        self.storage
            .handle()
            .create_lane_questions(
                lane.lane_id.clone(),
                group,
                event_bus::lane::QuestionRequester {
                    run_id: run.clone(),
                    root_run_id: run,
                    thread_id: lane.thread_id.clone(),
                },
                LaneDeliveryBinding::Bound,
                100,
            )
            .unwrap();
        event_bus::UserQuestion::group_id_for(&nonce)
    }
    fn waiting(&self, lane: &crate::lanes::LaneOpened, question_refs: Vec<String>) {
        let report = self
            .storage
            .handle()
            .append_lane_report_with_delivery(
                lane.lane_id.clone(),
                1,
                event_bus::LaneReportInput {
                    status: LaneStatus::Waiting,
                    summary: "waiting for answers".into(),
                    artifact_refs: vec![],
                    artifact_revision: None,
                    failure_episode: None,
                    needs_human: true,
                    question_refs,
                    reason_code: None,
                    producer: event_bus::LaneReportProducer::LaneAgent,
                },
                100,
            )
            .unwrap()
            .report;
        self.runtime.record_lane_report_progress(&report).unwrap()
    }
    /// On a private connection, which does not enforce foreign keys: for tests that remove
    /// referenced rows, set pragmas or open their own transaction.
    fn sql(&self, sql: &str) {
        rusqlite::Connection::open(&self.config.db_path)
            .unwrap()
            .execute_batch(sql)
            .unwrap()
    }
    /// In one transaction on the writer connection, for tests that open no second one.
    fn writer_sql(&self, sql: &str) {
        self.storage.handle().execute_batch_for_test(sql).unwrap()
    }
    fn receipts(&self) -> usize {
        self.storage.handle().query_row_for_test("SELECT count(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='lane_notification'").unwrap()
    }
    fn credits(&self, run: RunId) -> crate::budget_tracker::SpawnCredits {
        let record = self
            .runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap();
        serde_json::from_str::<crate::restore::RunRestoreDescriptor>(&record.config_json)
            .unwrap()
            .spawn_credits
    }
    async fn drive(&self) -> LaneDeliveryOutcome {
        self.runtime
            .drive_lane_deliveries("delivery-lead")
            .await
            .unwrap()
    }
}
#[tokio::test]
async fn ten_sources_single_flight_bounded_details_and_receipts() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let mut lanes = Vec::new();
    for n in 0..10 {
        lanes.push(f.lane(lead, &format!("lane-{n}")).await)
    }
    f.finish(lead).await;
    for lane in &lanes {
        f.report(lane, Some(1), LaneStatus::Ready)
    }
    let barrier = Arc::new(tokio::sync::Barrier::new(11));
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let r = f.runtime.clone();
        let b = barrier.clone();
        tasks.push(tokio::spawn(async move {
            b.wait().await;
            r.drive_lane_deliveries("delivery-lead").await.unwrap()
        }))
    }
    barrier.wait().await;
    let mut received = 0;
    for task in tasks {
        if let LaneDeliveryOutcome::Delivered { notifications } = task.await.unwrap() {
            received += notifications
        }
    }
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(received, 10);
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(f.receipts(), 10);
    let requests = f.model.requests.lock().unwrap();
    let notice = requests
        .last()
        .unwrap()
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            ContentBlock::Text { text }
                if text.starts_with("[Agent-authored lane notifications") =>
            {
                Some(text)
            }
            _ => None,
        })
        .unwrap();
    assert!(notice.len() <= storage::lane_delivery::LANE_DELIVERY_PAGE_BYTES);
    for lane in &lanes {
        assert!(notice.contains(&lane.lane_id))
    }
    assert_eq!(
        f.storage
            .handle()
            .lane_inbox("delivery-lead".into(), String::new())
            .unwrap()
            .len(),
        10
    );
}
#[tokio::test]
async fn twenty_five_progress_wakes_leave_auto_wake_budget_unchanged() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "progress").await;
    f.finish(lead).await;
    f.runtime.shared.auto_wakes.lock().unwrap().insert(lead, 20);
    for n in 1..=25 {
        f.report(&lane, Some(n), LaneStatus::Ready);
        assert_eq!(
            f.drive().await,
            LaneDeliveryOutcome::Delivered { notifications: 1 }
        );
        f.runtime.wait(lead).await.unwrap();
    }
    assert_eq!(host.restores.load(Ordering::SeqCst), 25);
    assert_eq!(f.runtime.shared.auto_wakes.lock().unwrap()[&lead], 20);
    assert_eq!(f.receipts(), 25);
    assert!(
        !f.storage
            .handle()
            .lane_wake_guard(lane.lane_id)
            .unwrap()
            .suppressed
    );
}
#[tokio::test]
async fn guard_is_per_source_durable_and_finish_independent() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "loop").await;
    let other = f.lane(lead, "healthy").await;
    f.finish(lead).await;
    for n in 0..20 {
        f.question(&lane, n);
        assert_eq!(
            f.drive().await,
            LaneDeliveryOutcome::Delivered { notifications: 1 }
        );
        f.runtime.wait(lead).await.unwrap();
    }
    f.question(&lane, 20);
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    let guard = f
        .storage
        .handle()
        .lane_wake_guard(lane.lane_id.clone())
        .unwrap();
    assert!(guard.suppressed);
    assert_eq!(guard.no_progress_batches, 20);
    f.report(&other, Some(1), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.runtime.wait(lead).await.unwrap();
    // A fresh runtime and writer (no in-memory flight/guard state) still defer it.
    let reopened = storage::Storage::open(f.config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let restarted = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&f.config, reopened.handle()).unwrap());
    let host = f
        .runtime
        .shared
        .lanes
        .delivery
        .host
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    *restarted.shared.lanes.delivery.host.lock().unwrap() = Some(host);
    assert_eq!(
        restarted
            .drive_lane_deliveries("delivery-lead")
            .await
            .unwrap(),
        LaneDeliveryOutcome::Empty
    );
    f.report(&lane, None, LaneStatus::Working);
    assert!(
        f.storage
            .handle()
            .lane_wake_guard(lane.lane_id.clone())
            .unwrap()
            .suppressed
    );
    f.report(&lane, Some(7), LaneStatus::Ready);
    assert!(
        !f.storage
            .handle()
            .lane_wake_guard(lane.lane_id.clone())
            .unwrap()
            .suppressed
    );
    assert!(matches!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { .. }
    ));
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(
        f.runtime.inspect_agent(lead).unwrap().phase,
        AgentRunPhase::Done
    );
}
#[tokio::test]
async fn stop_at_restore_boundary_requires_explicit_resume() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "stop").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    host.stop.store(true, Ordering::SeqCst);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
    );
    assert_eq!(f.receipts(), 0);
    assert!(
        f.storage
            .handle()
            .lane_delivery_destination("delivery-lead".into())
            .unwrap()
            .unwrap()
            .stopped
    );
    f.report(&lane, Some(2), LaneStatus::Ready);
    assert!(matches!(
        f.drive().await,
        LaneDeliveryOutcome::Stopped | LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
    ));
    f.runtime
        .resume_chat(lead, host.target.authority.clone())
        .unwrap();
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(f.receipts(), 2);
    assert!(
        !f.storage
            .handle()
            .lane_delivery_destination("delivery-lead".into())
            .unwrap()
            .unwrap()
            .stopped
    );
}
#[tokio::test]
async fn snapshot_failure_releases_lease_without_provider_send() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "snapshot").await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    let before = f.model.requests.lock().unwrap().len();
    f.sql("CREATE TRIGGER fail_lane_receipt BEFORE INSERT ON host_input_receipts WHEN json_extract(NEW.provenance_json,'$.kind')='lane_notification' BEGIN SELECT RAISE(ABORT,'injected'); END;");
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed)
    );
    assert_eq!(f.receipts(), 0);
    assert_eq!(f.model.requests.lock().unwrap().len(), before);
    f.sql("DROP TRIGGER fail_lane_receipt");
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
}
#[tokio::test]
async fn provider_rejection_keeps_credit_pending_until_successful_restore() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "unpresented").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    let before = f.model.requests.lock().unwrap().len();
    f.model.fail_next.store(true, Ordering::SeqCst);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(
        f.runtime.inspect_agent(lead).unwrap().phase,
        AgentRunPhase::Error
    );
    assert_eq!(f.receipts(), 1);
    assert_eq!(f.model.requests.lock().unwrap().len(), before);
    let mut budget = crate::budget_tracker::BudgetCounters::default();
    budget.spawn_credits = f.credits(lead);
    assert_eq!(budget.spawn_credits.lane_presentations.len(), 1);
    assert!(budget.mark_lane_completed(&lane.lane_id));

    f.runtime
        .resume_chat(lead, host.target.authority.clone())
        .unwrap();
    f.runtime.wait_admission(lead).await.unwrap();
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(
        f.runtime.inspect_agent(lead).unwrap().phase,
        AgentRunPhase::Done
    );
    let mut budget = crate::budget_tracker::BudgetCounters::default();
    budget.spawn_credits = f.credits(lead);
    assert!(budget.spawn_credits.lane_presentations.is_empty());
    assert!(!budget.mark_lane_completed(&lane.lane_id));
    assert_eq!(f.receipts(), 1);
}
#[tokio::test]
async fn cancellation_before_provider_send_keeps_credit_pending() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "cancelled-presentation").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    let before = f.model.requests.lock().unwrap().len();
    f.model.block_next.store(true, Ordering::SeqCst);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.model.blocked.notified().await;
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(f.model.requests.lock().unwrap().len(), before);
    let mut budget = crate::budget_tracker::BudgetCounters::default();
    budget.spawn_credits = f.credits(lead);
    assert_eq!(budget.spawn_credits.lane_presentations.len(), 1);
    assert!(budget.mark_lane_completed(&lane.lane_id));
}

async fn recovery_of_unpresented_receipt(fail_ack: bool) {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "crash-before-provider").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    let before = f.model.requests.lock().unwrap().len();
    f.model.fail_next.store(true, Ordering::SeqCst);
    if fail_ack {
        f.sql("CREATE TRIGGER fail_recovery_ack BEFORE UPDATE OF state ON lane_notifications WHEN NEW.state='acked' BEGIN SELECT RAISE(ABORT,'injected'); END;");
        assert!(
            f.runtime
                .drive_lane_deliveries("delivery-lead")
                .await
                .is_err()
        );
        f.sql("DROP TRIGGER fail_recovery_ack");
    } else {
        assert_eq!(
            f.drive().await,
            LaneDeliveryOutcome::Delivered { notifications: 1 }
        );
    }
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(f.model.requests.lock().unwrap().len(), before);
    if fail_ack {
        // The provider rejected before sending any input. Freeze the same saved
        // receiver input at its pre-finalization crash phase, not Error/Done.
        f.sql(&format!(
            "UPDATE run_contexts SET terminal_phase='Checkpoint' WHERE run_id='{lead}'"
        ));
    }
    assert!(
        f.storage
            .handle()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .contains(&"delivery-lead".into())
    );
    let storage = storage::Storage::open(f.config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let restarted = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&f.config, storage.handle()).unwrap());
    *restarted.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    restarted.drive_pending_lane_deliveries().await.unwrap();
    restarted.wait_admission(lead).await.unwrap();
    restarted.wait(lead).await.unwrap();
    assert_eq!(
        restarted.inspect_agent(lead).unwrap().phase,
        AgentRunPhase::Done
    );
    assert_eq!(host.restores.load(Ordering::SeqCst), 2);
    assert_eq!(f.model.requests.lock().unwrap().len(), before + 1);
    assert_eq!(f.receipts(), 1);
}
#[tokio::test]
async fn acknowledged_unpresented_delivery_recovers_on_startup() {
    recovery_of_unpresented_receipt(false).await;
}
#[tokio::test]
async fn received_unacked_unpresented_delivery_recovers_on_startup() {
    recovery_of_unpresented_receipt(true).await;
}
#[tokio::test]
async fn important_wake_includes_deferred_working_in_the_same_bounded_batch() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let working = f.lane(lead, "deferred-working").await;
    let ready = f.lane(lead, "wake-ready").await;
    f.finish(lead).await;
    f.report(&working, Some(1), LaneStatus::Working);
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);
    f.report(&ready, Some(1), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 2 }
    );
    f.runtime.wait(lead).await.unwrap();
    let requests = f.model.requests.lock().unwrap();
    let text = serde_json::to_string(requests.last().unwrap()).unwrap();
    assert!(text.contains(&working.lane_id) && text.contains(&ready.lane_id));
    assert_eq!(f.receipts(), 2);
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn receipt_before_ack_crash_repairs_without_reappend_or_wake() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "ack").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    f.sql("CREATE TRIGGER fail_lane_ack BEFORE UPDATE OF state ON lane_notifications WHEN NEW.state='acked' BEGIN SELECT RAISE(ABORT,'injected'); END;");
    assert!(
        f.runtime
            .drive_lane_deliveries("delivery-lead")
            .await
            .is_err()
    );
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(f.receipts(), 1);
    let requests = f.model.requests.lock().unwrap().len();
    f.sql("DROP TRIGGER fail_lane_ack");
    host.now.fetch_add(LEASE_NS, Ordering::SeqCst);
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(f.model.requests.lock().unwrap().len(), requests);
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
    assert!(
        f.storage
            .handle()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .is_empty()
    );
}
#[tokio::test]
async fn working_deferred_and_intervention_never_copies_input() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "milestone").await;
    f.finish(lead).await;
    f.report(&lane, None, LaneStatus::Working);
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);
    f.model.finish.store(false, Ordering::SeqCst);
    f.runtime
        .continue_goal(lead, "next user turn".into(), host.target.authority.clone())
        .unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;
    f.runtime
        .send_message(lane.root_run_id, "private lane input never copied".into())
        .unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let notices = f
        .storage
        .handle()
        .lane_inbox("delivery-lead".into(), String::new())
        .unwrap();
    assert!(
        notices
            .iter()
            .any(|n| matches!(n.kind, LaneNotificationKind::Intervention { .. }))
    );
    assert!(
        !serde_json::to_string(&notices)
            .unwrap()
            .contains("private lane input")
    );
}
#[tokio::test]
async fn nacks_hold_notifications_until_an_explicit_redrive() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "retry").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    for reason in [
        LaneDeliveryNack::UnknownThread,
        LaneDeliveryNack::BindingConflict,
    ] {
        *host.deny.lock().unwrap() = Some(reason);
        assert_eq!(f.drive().await, LaneDeliveryOutcome::Nacked(reason))
    }
    *host.deny.lock().unwrap() = None;
    host.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
    );
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(f.receipts(), 0);
    host.fail.store(false, Ordering::SeqCst);
    f.runtime.drive_pending_lane_deliveries().await.unwrap();
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(f.receipts(), 1);
}

#[tokio::test]
async fn a_crashed_claim_is_retried_at_the_exact_injected_lease_boundary() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "leased").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    let owner = host.target.owner();
    let h = f.storage.handle();
    let epoch = h
        .bind_lane_delivery_destination(
            "delivery-lead".into(),
            h.lane_delivery_destination("delivery-lead".into())
                .unwrap()
                .map_or(0, |d| d.epoch),
            owner.clone(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    let old = h
        .claim_lane_deliveries(LaneClaimRequest {
            destination_thread_id: "delivery-lead".into(),
            expected_destination_epoch: epoch,
            owner,
            token: "crashed-owner".into(),
            now_ns: 100,
            lease_until_ns: 200,
            allow_non_waking: false,
        })
        .unwrap();
    let LaneClaimResult::Claimed(old) = old else {
        panic!("claim missing")
    };
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Busy);
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);
    host.now.store(200, Ordering::SeqCst);
    assert!(h.ack_lane_delivery(old.clone(), 200).is_err());
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(f.receipts(), 1);
    // Once every row is already ACKed, even a late ACK is an idempotent no-op.
    h.ack_lane_delivery(old, 200).unwrap();
}

#[tokio::test]
async fn persisted_stop_survives_a_fresh_runtime_and_startup_scan() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "stopped-on-restart").await;
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
    f.runtime.wait(lead).await.unwrap();
    f.report(&lane, Some(1), LaneStatus::Ready);
    let storage = storage::Storage::open(f.config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let restarted = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&f.config, storage.handle()).unwrap());
    *restarted.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    restarted.drive_pending_lane_deliveries().await.unwrap();
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);
    assert_eq!(f.receipts(), 0);
    assert!(
        storage
            .handle()
            .lane_delivery_destination("delivery-lead".into())
            .unwrap()
            .unwrap()
            .stopped
    );
}

#[tokio::test]
async fn an_inactive_checkpoint_without_an_operator_stop_resumes_for_delivery() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "unknown-stop").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    f.sql(&format!(
        "UPDATE run_contexts SET terminal_phase='Checkpoint' WHERE run_id='{lead}'"
    ));
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(f.receipts(), 1);
    for root in [lead, lane.root_run_id] {
        f.runtime.stop(root, crate::StopScope::SelfOnly).unwrap();
        f.runtime.wait(root).await.unwrap();
    }
}
#[test]
fn binding_without_an_executor_remains_unbound() {
    let f = Fixture::new();
    let host = Arc::new(Host {
        target: LaneDeliveryTarget {
            root_run_id: RunId::new(1),
            generation: 1,
            authority: RunConfig::default(),
        },
        now: AtomicI64::new(100),
        restores: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        deny: Mutex::new(None),
    });
    assert!(f.runtime.bind_lane_delivery_host(host).is_none());
    assert_eq!(
        f.runtime.lane_delivery_binding(),
        LaneDeliveryBinding::Unbound
    );
}
#[tokio::test]
async fn host_entries_resolve_the_lane_ledger_binding_and_refuse_a_foreign_thread_resume() {
    let mut f = Fixture::new();
    let (lead, _host) = f.lead().await;
    let lane = f.lane(lead, "host-entries").await;

    let (root, generation) = f
        .runtime
        .lane_thread_binding(&lane.thread_id)
        .unwrap()
        .expect("a started lane has a ledger binding");
    assert_eq!(root, lane.root_run_id);
    assert!(generation > 0);
    assert_eq!(
        f.runtime.lane_thread_binding("delivery-lead").unwrap(),
        None,
        "a lead is not a lane"
    );

    assert!(
        f.runtime
            .resume_lane_deliveries("another-thread", lead)
            .is_err(),
        "a root that is not the named thread's is refused, not ignored"
    );
    f.runtime
        .resume_lane_deliveries("delivery-lead", lead)
        .unwrap();
}
#[tokio::test]
async fn a_host_resume_never_clears_a_stop_and_says_to_continue_the_lead() {
    let mut f = Fixture::new();
    let (lead, _host) = f.lead().await;
    let _lane = f.lane(lead, "stopped-resume").await;
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
    f.runtime.wait(lead).await.unwrap();

    let refused = f
        .runtime
        .resume_lane_deliveries("delivery-lead", lead)
        .unwrap_err();

    assert!(refused.to_string().contains("continue it"), "{refused}");
    assert!(
        f.storage
            .handle()
            .lane_delivery_destination("delivery-lead".into())
            .unwrap()
            .unwrap()
            .stopped,
        "the durable Stop is kept until the user continues the lead"
    );
}
#[tokio::test]
async fn a_thread_without_lanes_announces_no_delivery_state_change() {
    let mut f = Fixture::new();
    let (lead, _host) = f.lead().await;

    f.runtime
        .resume_lane_deliveries("delivery-lead", lead)
        .unwrap();
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
    // The lead's Stopped phase ends the stop: every announcement of it came before.
    loop {
        let event = f.events.recv().await.unwrap();
        assert!(
            !matches!(&event.kind, event_bus::EventKind::Diagnostic(d)
                if d.source == "lane_delivery" && d.thread_id.is_some()),
            "{event:?}"
        );
        if matches!(&event.kind, event_bus::EventKind::Lifecycle(
            event_bus::LifecycleEvent::AgentRunStateChanged { run_id, to, .. }
        ) if *run_id == lead.to_string() && *to == AgentRunPhase::Stopped)
        {
            break;
        }
    }
}
