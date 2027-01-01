//! A lane root that finished on the Claude Agent SDK backend is continued in place by a lane
//! input of its lead (ADR 0048, case (5)): the real runtime, run store, lane delivery and receive
//! loop against the pinned bundle and the input-derived mock. The test drives every delivery
//! (`lane_delivery_test_control`); no test here waits on a clock for a result.
use super::finished_child::assert_paired_read;
use super::finished_continuation::{
    CONTINUE_TEXT, UserWrites, error_reason, occurrences, press_continue_on, saved_blocks,
};
use super::*;
use crate::support::single_question::SingleQuestion as _;
use claude_agent_sdk_support::continuity::assert_next_turn_reuses_with;
use claude_agent_sdk_support::finished_continuation::{
    NOT_FROM_USER_NOTICE, Start, assert_continued_boundary, assert_continued_with,
    assert_next_turn, host_tools_in, requests_with,
};
use claude_agent_sdk_support::no_boundary::allowance_used;
use runtime::lane_delivery::{
    FinishedLaneBoundary, LaneDeliveryHost, LaneDeliveryOutcome, LaneDeliveryTarget,
};
use runtime::lane_instructions::{LaneInstructionAction, LaneInstructionRequest};
use runtime::{Role, RunConfig};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
};
use storage::lane_delivery::{
    LaneDeliveryNack, LaneDestinationAction, LaneGroupAction, LaneGroupMutation, LaneRecoveryState,
    QuestionRequester,
};
use storage::lane_management::{LaneManagementAction, LaneManagementRequest, ManagedLanePolicy};
use tokio::sync::Notify;

/// What tells the lead's requests from the lane root's: each one's first input carries its own.
const LEAD_TOKEN: &str = "lead-token-7f3a";
const LANE_TOKEN: &str = "lane-token-9c1e";
const LEAD_THREAD: &str = "finished-lane-lead";
/// More than one claim lease and any recovery delay.
const STEP_NS: i64 = 60_000_000_000;

const STOP_UNCONFIRMED: &str = "Lane root not continued: its old Claude Agent SDK processes are not confirmed stopped, so nothing was sent; your input stays in its conversation. Once they are gone, press Continue on the lane's root (empty composer), or send the input again.";
const NOT_RECEIVED: &str = "Lane root not continued: the input it was woken for was not received, so nothing was sent. An input still pending is delivered again; otherwise send it again.";
const AWAITS_INPUT: &str = "lane_wake_awaits_explicit_input";
/// The reason a lead input gets while a close stands for the lane.
const LANE_CLOSED: &str = "this run's lane is closed, so a lead input does not continue the finished root; the user must press Continue or send a message on the root (nothing was sent now)";
/// The reason a lane input that is not proven current gets, also for a detached lane.
const LANE_STALE: &str = "a lane input for this run is not proven to come from its lane's current lead and management, or the lane is detached; the user must press Continue or send a message on the root (nothing was sent now)";

#[derive(Default)]
struct Host {
    targets: Mutex<HashMap<String, LaneDeliveryTarget>>,
    now: AtomicI64,
}

impl LaneDeliveryHost for Host {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        self.targets
            .lock()
            .unwrap()
            .get(thread)
            .cloned()
            .ok_or(LaneDeliveryNack::UnknownThread)
    }

    fn now_ns(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// A pause of the woken loop at a boundary, armed for one pass.
#[derive(Default)]
struct Pause {
    armed: AtomicBool,
    reached: Notify,
    release: Notify,
}

#[derive(Default)]
struct Gate {
    restored: Pause,
    received: Pause,
}

impl Gate {
    fn at(&self, boundary: FinishedLaneBoundary) -> &Pause {
        match boundary {
            FinishedLaneBoundary::FinishedLaneRestored => &self.restored,
            FinishedLaneBoundary::FinishedLaneReceived => &self.received,
        }
    }

    fn arm(&self, boundary: FinishedLaneBoundary) {
        self.at(boundary).armed.store(true, Ordering::SeqCst);
    }

    async fn reached(&self, boundary: FinishedLaneBoundary) {
        self.at(boundary).reached.notified().await;
    }

    fn release(&self, boundary: FinishedLaneBoundary) {
        self.at(boundary).release.notify_one();
    }

    fn install(self: &Arc<Self>, runtime: &runtime::AgentRuntime) {
        let gate = self.clone();
        runtime.set_finished_lane_probe(move |_, boundary| {
            let gate = gate.clone();
            Box::pin(async move {
                let pause = gate.at(boundary);
                if pause.armed.swap(false, Ordering::SeqCst) {
                    pause.reached.notify_one();
                    pause.release.notified().await;
                }
            })
        });
    }
}

struct Lane {
    rig: Rig,
    lead: RunId,
    lane_id: String,
    thread: String,
    root: RunId,
    host: Arc<Host>,
    gate: Arc<Gate>,
}

fn authority() -> RunConfig {
    RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

fn brief(objective: String) -> event_bus::LaneBrief {
    event_bus::LaneBrief {
        verification_requirements: Default::default(),
        objective,
        inputs: vec![],
        deliverables: vec!["artifact".into()],
        acceptance_criteria: vec!["review".into()],
        constraints: vec![],
        workspace: Default::default(),
        report_policy: event_bus::LanePolicy::Attached,
    }
}

/// A live lead and its lane root, which answered its brief once and waits.
async fn waiting_lane() -> Lane {
    waiting_lane_on(Rig::start_observing_mcp().await).await
}

/// [`waiting_lane`] on `rig`, which has no storage yet.
async fn waiting_lane_on(rig: Rig) -> Lane {
    let rig = rig.with_storage();
    rig.runtime.lane_delivery_test_control(true, None);
    let gate = Arc::new(Gate::default());
    gate.install(&rig.runtime);
    let mut events = rig.bus.subscribe();
    let lead = rig.chat_as(
        Role::Orchestrator,
        LEAD_THREAD,
        &format!("{LEAD_TOKEN} opening"),
    );
    until_phase(&mut events, lead, AgentRunPhase::Waiting).await;
    let host = Arc::new(Host::default());
    host.now.store(1_000, Ordering::SeqCst);
    host.targets.lock().unwrap().insert(
        LEAD_THREAD.into(),
        LaneDeliveryTarget {
            root_run_id: lead,
            generation: 1,
            authority: authority(),
        },
    );
    assert!(
        rig.runtime.bind_lane_delivery_host(host.clone()).is_none(),
        "a manual drive starts no worker"
    );
    let mut events = rig.bus.subscribe();
    let opened = rig
        .runtime
        .open_lane(
            lead,
            "finished-lane",
            brief(format!("{LANE_TOKEN} do the lane work")),
        )
        .unwrap();
    let root = opened.root_run_id;
    until_phase(&mut events, root, AgentRunPhase::Waiting).await;
    let (_, generation) = rig
        .runtime
        .lane_thread_binding(&opened.thread_id)
        .unwrap()
        .unwrap();
    host.targets.lock().unwrap().insert(
        opened.thread_id.clone(),
        LaneDeliveryTarget {
            root_run_id: root,
            generation,
            authority: authority(),
        },
    );
    Lane {
        rig,
        lead,
        lane_id: opened.lane_id,
        thread: opened.thread_id,
        root,
        host,
        gate,
    }
}

/// A lane root that ended with `finish`, its SDK session released. The host recorded no
/// completed text turn: the `finish` alone proves that its last turn ended.
async fn finished_lane() -> Lane {
    finish(waiting_lane().await).await
}

/// Ends the waiting lane root with its own `finish`.
async fn finish(lane: Lane) -> Lane {
    let mut events = lane.rig.bus.subscribe();
    lane.rig
        .runtime
        .send_message(
            lane.root,
            r#"[call-tool:finish:{"result":"lane done"}]"#.into(),
        )
        .unwrap();
    until_phase(&mut events, lane.root, AgentRunPhase::Done).await;
    lane.rig.runtime.wait(lane.root).await.unwrap();
    sdk::wait_retired().await;
    lane
}

/// Rewrites the saved record of the finished lane root into one that ends with its first
/// completed text turn, with the host's proof of that completion.
fn end_with_completed_turn(lane: &Lane) {
    let mut record = stored(&lane.rig, lane.root);
    let mut messages: Vec<Value> = serde_json::from_str(&record.messages_json).unwrap();
    let answer = messages
        .iter()
        .position(|message| message["role"] == "assistant")
        .expect("the first turn was answered");
    messages.truncate(answer + 1);
    let mut config: Value = serde_json::from_str(&record.config_json).unwrap();
    config["completed_turn_end"] = json!(messages.len());
    record.config_json = config.to_string();
    record.messages_json = serde_json::to_string(&messages).unwrap();
    record.host_inputs_json = "[]".into();
    lane.rig
        .db
        .as_ref()
        .unwrap()
        .handle()
        .upsert_run_context(&record)
        .unwrap();
}

impl Lane {
    fn store(&self) -> storage::StorageHandle {
        self.rig.db.as_ref().unwrap().handle()
    }

    fn record(&self) -> storage::lanes::LaneRecord {
        self.store().lane(&self.lane_id).unwrap().unwrap()
    }

    fn instruct(&self, operation: &str, action: LaneInstructionAction) -> String {
        let before = self.pending_ids();
        let lane = self.record();
        self.rig
            .runtime
            .send_lane_instruction(
                self.lead,
                LaneInstructionRequest {
                    operation_id: operation.into(),
                    lane_id: self.lane_id.clone(),
                    expected_management_revision: lane.management_revision,
                    expected_brief_revision: lane.brief_revision,
                    action,
                },
            )
            .unwrap();
        let mut added: Vec<String> = self
            .pending_ids()
            .into_iter()
            .filter(|id| !before.contains(id))
            .collect();
        assert_eq!(added.len(), 1, "one notice for the instruction");
        added.remove(0)
    }

    /// The lead's `lane_send`; the ID of its notice.
    fn supplement(&self, operation: &str, message: &str) -> String {
        self.instruct(
            operation,
            LaneInstructionAction::Supplement {
                message: message.into(),
            },
        )
    }

    /// The notices of the lane's thread that no run has received.
    fn pending_ids(&self) -> Vec<String> {
        self.store()
            .lane_inbox(self.thread.clone(), String::new())
            .unwrap()
            .into_iter()
            .map(|notice| notice.notification_id)
            .filter(|id| self.receipts(id) == 0)
            .collect()
    }

    /// Delivered lane receipts of the notice `id`.
    fn receipts(&self, id: &str) -> usize {
        self.store()
            .host_input_receipts(&[format!("lane-notification:{id}")])
            .unwrap()
            .into_iter()
            .filter(|receipt| receipt.status == storage::HostInputStatus::Delivered)
            .count()
    }

    fn lane_requests(&self) -> usize {
        requests_with(&self.rig, LANE_TOKEN).len()
    }

    fn assert_lead_not_asked(&self) {
        assert_eq!(requests_with(&self.rig, LEAD_TOKEN).len(), 1);
    }

    fn start(&self) -> Start {
        Start::of_with(&self.rig, self.root, LANE_TOKEN)
    }

    async fn drive(&self) -> LaneDeliveryOutcome {
        self.rig
            .runtime
            .drive_lane_deliveries(&self.thread)
            .await
            .unwrap()
    }

    /// One drive on its own task, for a loop that the gate pauses.
    fn spawn_drive(&self) -> tokio::task::JoinHandle<LaneDeliveryOutcome> {
        let runtime = self.rig.runtime.clone();
        let thread = self.thread.clone();
        tokio::spawn(async move { runtime.drive_lane_deliveries(&thread).await.unwrap() })
    }

    /// Drives a delivery that wakes the finished root and waits for its first turn.
    async fn deliver(&self, notifications: usize) {
        let mut events = self.rig.bus.subscribe();
        assert_eq!(
            self.drive().await,
            LaneDeliveryOutcome::Delivered { notifications }
        );
        until_phase(&mut events, self.root, AgentRunPhase::Waiting).await;
    }

    /// Drives a delivery whose continuation is refused after the input is received; the reason.
    async fn deliver_refused(&self) -> String {
        let mut events = self.rig.bus.subscribe();
        assert_eq!(
            self.drive().await,
            LaneDeliveryOutcome::Delivered { notifications: 1 }
        );
        let reason = error_reason(&mut events, self.root).await;
        sdk::wait_retired().await;
        reason
    }

    async fn assert_continued(&self, start: &Start, unknown: bool) -> Vec<String> {
        let mut events = self.rig.bus.subscribe();
        let texts = assert_continued_with(
            LANE_TOKEN,
            &self.rig,
            &self.rig.runtime,
            &mut events,
            self.root,
            start,
            unknown,
        )
        .await;
        self.assert_lead_not_asked();
        texts
    }

    /// The host texts of the root's latest request.
    fn latest_wire(&self) -> String {
        requests_with(&self.rig, LANE_TOKEN)
            .last()
            .expect("a request")
            .body["messages"]
            .to_string()
    }

    fn latest_report(&self) -> Option<event_bus::LaneReport> {
        self.store()
            .lane_reports(&self.lane_id, 0, 50)
            .unwrap()
            .reports
            .pop()
    }

    fn assert_report(&self, summary: &str) {
        let report = self.latest_report().expect("a report");
        assert_eq!(report.summary, format!("{summary} (run {})", self.root));
        assert_eq!(report.status, event_bus::LaneStatus::Failed);
    }

    fn pending(&self) -> sdk::PendingView {
        sdk::pending_of(&self.root.to_string())
            .unwrap()
            .expect("the continuation is marked")
    }

    fn advance(&self) {
        self.host.now.fetch_add(STEP_NS, Ordering::SeqCst);
    }

    /// Moves the launch record of the root's last SDK process away, so that its stop cannot be
    /// confirmed. The lead's records are not touched.
    fn take_launch_record(&self) -> (PathBuf, Vec<u8>) {
        let root = self.root.to_string();
        let launch = self
            .rig
            .run_dirs()
            .into_iter()
            .map(|dir| dir.join("launch.json"))
            .find(|launch| {
                std::fs::read(launch)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .is_some_and(|record| record["run_id"] == root.as_str())
            })
            .expect("the root keeps its launch record when it ends");
        let bytes = std::fs::read(&launch).unwrap();
        std::fs::remove_file(&launch).unwrap();
        (launch, bytes)
    }

    /// The lane root's own question, as `ask_user` would have stored it.
    fn ask(&self, binding: event_bus::lane::LaneDeliveryBinding) -> event_bus::UserQuestion {
        let root = self.root.to_string();
        let question = event_bus::UserQuestion::new_single(
            "finishedlanequestion",
            &root,
            &root,
            "lane",
            "which scope?",
            vec![],
            false,
        );
        let id = question.id.clone();
        self.store()
            .create_lane_question(
                self.lane_id.clone(),
                question,
                QuestionRequester {
                    run_id: root.clone(),
                    root_run_id: root,
                    thread_id: self.thread.clone(),
                },
                binding,
                100,
            )
            .unwrap();
        self.rig.runtime.user_question(&id).unwrap().unwrap()
    }

    /// The lead answers its queued question, or hands it to the user.
    fn decide(&self, question: &event_bus::UserQuestion, action: LaneGroupAction) {
        let queued = self
            .store()
            .lane_questions(LEAD_THREAD.into(), None)
            .unwrap()
            .questions
            .into_iter()
            .find(|queued| queued.id == question.id)
            .expect("the lead's queue holds the question");
        self.store()
            .mutate_lane_question_group(LaneGroupMutation {
                lane_id: self.lane_id.clone(),
                group_id: queued.group_id,
                lead_thread_id: LEAD_THREAD.into(),
                expected_management_revision: queued.management_revision.unwrap(),
                expected_routing_revision: queued.routing_revision,
                operation_id: "decide".into(),
                action,
                at_ns: 100,
            })
            .unwrap();
    }
}

// Given: a finished lane root (ended by `finish`) on the SDK backend and its live lead
// When: the lead sends a supplement and the delivery is driven
// Then: the same run is continued from one host summary; the input arrives once, with one lane
//       receipt; the next turn reuses the prefix; a second drive does nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_supplement_continues_a_finished_sdk_lane_root_once() {
    let lane = finished_lane().await;
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();

    lane.deliver(1).await;

    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(lane.receipts(&id), 1);
    let sent = lane.lane_requests();
    assert_eq!(lane.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(lane.lane_requests(), sent);
    lane.assert_lead_not_asked();
}

// Given: a finished lane root continued once by its lead's supplement, whose turn failed
// When: the lead sends further inputs, and the user then presses Continue
// Then: each lead input is refused with the fixed reason before it is reserved or received and
//       nothing is sent; Continue continues the root from a summary and leaves the allowance
//       used; its completed turn gives it back. The new session got the accepted input and the
//       Continue input but no refused one, under the current catalog, and the next turn reuses
//       its input
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_input_does_not_continue_a_lane_root_twice_without_a_completed_turn() {
    const SPENT: &str = "Lane root not continued: a host summary already continued it once without its user's input and no turn has completed since, so a lead input does not start another; the user's message or Continue on the root continues it. Nothing was recorded or sent";
    let lane = finished_lane().await;
    // An explicit model keeps the refused request from cooling the role chain down, which would
    // refuse the later wakes before the allowance is looked at.
    let mut record = stored(&lane.rig, lane.root);
    let mut config: Value = serde_json::from_str(&record.config_json).unwrap();
    config["model_preference"] = serde_json::to_value(run_config().model_preference).unwrap();
    record.config_json = config.to_string();
    lane.store().upsert_run_context(&record).unwrap();
    // The turn asks a question, and the request with that call's result is the one refused.
    lane.supplement("s1", "SUPPLEMENT-ONE [ask-one-question]");
    lane.rig
        .mock
        .rate_limit_response(lane.rig.mock.requests().len() + 2);
    lane.deliver_refused().await;
    assert!(allowance_used(&lane.rig, lane.root));
    assert_eq!(lane.rig.copy_of(lane.root), None, "no session is recorded");

    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    let requests = lane.rig.mock.requests().len();
    let checkpoints = stored_checkpoints(&lane.rig, lane.root).len();
    for _ in 0..2 {
        lane.advance();
        assert_eq!(
            lane.drive().await,
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
        );
        assert_eq!(lane.receipts(&second), 0);
        assert_eq!(sdk::pending_of(&lane.root.to_string()).unwrap(), None);
        assert_eq!(lane.rig.mock.requests().len(), requests);
        assert_eq!(stored_checkpoints(&lane.rig, lane.root).len(), checkpoints);
        assert!(allowance_used(&lane.rig, lane.root));
    }
    let report = lane.latest_report().expect("a report");
    assert_eq!(report.status, event_bus::LaneStatus::Failed);
    assert!(report.summary.contains(SPENT), "{}", report.summary);

    let start = lane.start();
    lane.rig.mock.hold_response(requests + 1);
    let mut events = lane.rig.bus.subscribe();
    assert_eq!(press_continue_on(&lane.rig.runtime, lane.root), None);
    lane.rig.mock.wait_requests(requests + 1).await;
    assert!(
        allowance_used(&lane.rig, lane.root),
        "the user's Continue gives nothing back"
    );
    assert_eq!(
        stored_checkpoints(&lane.rig, lane.root).len(),
        checkpoints + 1
    );
    lane.rig.mock.release();
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    assert!(!allowance_used(&lane.rig, lane.root), "its turn completed");

    let texts = lane.assert_continued(&start, true).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(
        occurrences(&texts, "SUPPLEMENT-TWO"),
        0,
        "a refused input was never received: {texts:?}"
    );
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
    assert!(texts.last().unwrap().ends_with(CONTINUE_TEXT), "{texts:?}");
}

// Given: the same, with a saved record that ends a turn the host proved complete
// When: the lead sends a supplement
// Then: the input is received once, by the summary's own step, and no mark of a possible
//       duplicate rides with it
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_supplement_continues_a_finished_lane_root_with_a_completed_turn_record() {
    let lane = finished_lane().await;
    end_with_completed_turn(&lane);
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneRestored);

    let drive = lane.spawn_drive();
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneRestored)
        .await;
    assert_eq!(
        lane.receipts(&id),
        0,
        "the restored turn's wait did not receive the input"
    );
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    assert_eq!(
        drive.await.unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;

    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(lane.receipts(&id), 1);
}

// Given: the same, where the supplement makes the continued root ask the user in its first turn
// When: the lead sends it
// Then: the input is received through the finished root's own receipt step, and the question
//       stores nothing about what woke the root: a lead's instruction is not a wake source, and
//       the saved turn was complete with nothing blocking
#[tokio::test(flavor = "multi_thread")]
async fn a_question_asked_on_a_lead_supplement_names_no_wake_source() {
    let lane = finished_lane().await;
    end_with_completed_turn(&lane);
    let id = lane.supplement("s1", "SUPPLEMENT-ONE [ask-one-question]");
    let before = lane.lane_requests();
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneRestored);

    let drive = lane.spawn_drive();
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneRestored)
        .await;
    assert_eq!(lane.receipts(&id), 0);
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    assert_eq!(
        drive.await.unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    assert_eq!(lane.receipts(&id), 1);

    let requests = requests_with(&lane.rig, LANE_TOKEN);
    assert_eq!(requests.len(), before + 2, "the call and its result");
    let texts = claude_agent_sdk_support::continuity::host_first_input_texts(&requests[before]);
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    let db = storage::Database::open(&storage::StorageConfig {
        db_path: lane.rig.dir.path().join("sdk-e2e.db"),
        ..Default::default()
    })
    .unwrap();
    let questions = db.user_questions_for_run(&lane.root.to_string()).unwrap();
    let [question] = questions.as_slice() else {
        panic!("one question: {questions:?}");
    };
    let result = requests[before + 1]
        .tool_results
        .last()
        .expect("the call's result");
    assert!(!result.is_error, "{}", result.text);
    assert_eq!(
        serde_json::from_str::<Value>(&result.text).unwrap(),
        json!({"group_id": question.group_id, "questions": [{
            "question_id": question.id, "status": "pending", "blocking": false,
            "delivery": "Your lane lead will answer or route this question to the user."
        }]})
    );
    let refs = db.question_group_refs(&question.group_id).unwrap();
    assert_eq!((refs.refs, refs.skipped, refs.beyond), (vec![], 0, false));
    let summary = db.question_wake_summary(&question.group_id).unwrap();
    assert_eq!((summary.value, summary.skipped), (None, 0));
}

// Given: a finished lane root
// When: the lead revises the brief and sends nothing else
// Then: the root is continued and the revision arrives once
#[tokio::test(flavor = "multi_thread")]
async fn a_brief_revision_alone_wakes_a_finished_lane_root() {
    let lane = finished_lane().await;
    let id = lane.instruct(
        "r1",
        LaneInstructionAction::ReviseBrief {
            brief: brief(format!("{LANE_TOKEN} REVISED-OBJECTIVE")),
        },
    );
    let start = lane.start();

    lane.deliver(1).await;

    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "REVISED-OBJECTIVE"), 1, "{texts:?}");
    assert_eq!(lane.receipts(&id), 1);
}

async fn answered_question_continues(by_user: bool, after_policy_change: bool) {
    let lane = finished_lane().await;
    if after_policy_change {
        lane.change_policy();
    }
    let question = lane.ask(event_bus::lane::LaneDeliveryBinding::Bound);
    if by_user {
        lane.decide(&question, LaneGroupAction::RouteToUser { note: None });
        lane.rig
            .runtime
            .answer_user_question(&question.id, "ANSWER-TEXT scope B")
            .unwrap();
    } else {
        lane.decide(
            &question,
            LaneGroupAction::Answer {
                answers: vec![(question.id.clone(), "ANSWER-TEXT scope A".into())],
                origin: event_bus::AnswerOrigin::LaneLead {
                    run_id: lane.lead.to_string(),
                    thread_id: LEAD_THREAD.into(),
                },
            },
        );
    }
    let [id] = <[String; 1]>::try_from(lane.pending_ids()).expect("the answer notice");
    let start = lane.start();

    lane.deliver(1).await;

    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "ANSWER-TEXT"), 1, "{texts:?}");
    assert_eq!(
        lane.latest_wire().matches("ANSWER-TEXT").count(),
        1,
        "the next turn does not add the answer again"
    );
    assert_eq!(lane.receipts(&id), 1);
}

// Given: a finished lane root with a question of its own
// When: its lead answers it
// Then: the root is continued and the answer is in the first request exactly once
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_answer_continues_a_finished_lane_root() {
    answered_question_continues(false, false).await;
}

// Given: a finished lane root with a question of its own that the lead handed to the user
// When: the user answers it
// Then: the root is continued and the answer is in the first request exactly once
#[tokio::test(flavor = "multi_thread")]
async fn a_user_answer_via_the_lead_continues_a_finished_lane_root() {
    answered_question_continues(true, false).await;
}

// Given: a finished lane root whose lane's policy a person then changed
// When: its lead sends a supplement
// Then: an input of the current management continues the root under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_supplement_after_a_policy_change_continues_a_finished_lane_root() {
    let lane = finished_lane().await;
    lane.change_policy();
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();

    lane.deliver(1).await;

    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(lane.receipts(&id), 1);
}

// Given: the same change, and then a question of the root
// When: its lead answers it
// Then: the same
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_answer_after_a_policy_change_continues_a_finished_lane_root() {
    answered_question_continues(false, true).await;
}

// Given: the same change, and then a question the lead hands to the user
// When: the user answers it
// Then: the same
#[tokio::test(flavor = "multi_thread")]
async fn a_user_answer_handed_over_after_a_policy_change_continues_a_finished_lane_root() {
    answered_question_continues(true, true).await;
}

// Given: a finished lane root whose old SDK processes cannot be confirmed stopped
// When: the lead sends a supplement, and the user then presses Continue on the root
// Then: the input is received but nothing is sent; the run ends with the way on, the lead gets
//       the fixed reason; Continue delivers the input once
#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_stop_reports_a_fixed_reason_and_continue_delivers_the_input_once() {
    let lane = finished_lane().await;
    lane.take_launch_record();
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();

    let reason = lane.deliver_refused().await;

    assert!(reason.contains(sdk::STOP_UNCONFIRMED_TAG), "{reason}");
    assert!(
        reason.contains("press Continue with an empty composer on the root"),
        "{reason}"
    );
    assert_eq!(lane.lane_requests(), start.before, "nothing was sent");
    assert_eq!(lane.receipts(&id), 1);
    let pending = lane.pending();
    assert_eq!(pending.input.prompt_id, format!("lane-notification:{id}"));
    let refusal = pending.refusal.expect("the refusal is numbered");
    lane.assert_report(STOP_UNCONFIRMED);

    let mut events = lane.rig.bus.subscribe();
    assert_eq!(
        press_continue_on(&lane.rig.runtime, lane.root),
        Some(refusal)
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
}

/// The refusal of the first supplement, with the stop then confirmable again: the mark and the
/// start of the continuation.
async fn refused_then_confirmable() -> (Lane, Start, String, sdk::PendingView) {
    let lane = finished_lane().await;
    let (launch, bytes) = lane.take_launch_record();
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.deliver_refused().await;
    assert_eq!(lane.lane_requests(), start.before, "nothing was sent");
    std::fs::write(launch, bytes).unwrap();
    let pending = lane.pending();
    assert!(pending.refusal.is_some());
    (lane, start, id, pending)
}

// Given: a finished lane root whose continuation was refused, and whose stop can be confirmed
//        again later
// When: deliveries run with no new input of the lead, and then the lead sends another
// Then: the root is not woken and nothing counts as a recovery failure; the new input continues
//       it and both inputs arrive once each
#[tokio::test(flavor = "multi_thread")]
async fn a_later_resend_continues_a_lane_root_that_waited_for_an_explicit_input() {
    let (lane, start, first, refused) = refused_then_confirmable().await;

    for _ in 0..4 {
        lane.advance();
        assert_eq!(lane.drive().await, LaneDeliveryOutcome::Empty);
    }
    let episode = lane
        .store()
        .active_lane_recovery(lane.thread.clone())
        .unwrap();
    assert!(episode.is_none_or(
        |episode| episode.attempts == 0 && episode.state != LaneRecoveryState::Suppressed
    ));
    assert_eq!(lane.pending(), refused);
    assert_eq!(lane.lane_requests(), start.before);
    assert_eq!(lane.receipts(&first), 1);

    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    lane.advance();
    lane.deliver(1).await;

    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 1, "{texts:?}");
    assert_eq!((lane.receipts(&first), lane.receipts(&second)), (1, 1));
}

// Given: a lane root that waits for an explicit input, and an answer of the user to a question
//        the lead never handed over
// When: that answer's notice is delivered again and again, and then the lead sends a supplement
// Then: each delivery is refused without counting, without a new report and with a diagnostic;
//       the supplement carries the answer along, each once
#[tokio::test(flavor = "multi_thread")]
async fn an_unrouted_user_answer_neither_wakes_nor_counts_against_a_waiting_lane_root() {
    let (lane, start, first, refused) = refused_then_confirmable().await;
    let question = lane.ask(event_bus::lane::LaneDeliveryBinding::Unbound);
    lane.rig
        .runtime
        .answer_user_question(&question.id, "ANSWER-TEXT unrouted")
        .unwrap();
    let answered = lane
        .rig
        .runtime
        .user_question(&question.id)
        .unwrap()
        .unwrap();
    assert!(matches!(
        answered.answer_origin,
        Some(event_bus::AnswerOrigin::Host { .. })
    ));
    assert!(
        !lane
            .store()
            .lane_question_routing(question.id.clone())
            .unwrap()
            .unwrap()
            .routed_by_lead
    );
    let [answer] = <[String; 1]>::try_from(lane.pending_ids()).expect("the answer notice");
    let report_seq = lane.latest_report().unwrap().report_seq;

    for _ in 0..4 {
        lane.advance();
        let mut events = lane.rig.bus.subscribe();
        assert_eq!(
            lane.drive().await,
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
        );
        let (seen, lag) = events.drain_pending_snapshot_counting_lag();
        assert_eq!(lag, 0);
        assert!(
            seen.iter().any(|event| matches!(
                &event.kind,
                EventKind::Diagnostic(diagnostic) if diagnostic.code == AWAITS_INPUT
            )),
            "{seen:?}"
        );
        let episode = lane
            .store()
            .active_lane_recovery(lane.thread.clone())
            .unwrap()
            .expect("the claim's episode");
        assert_eq!(episode.attempts, 0);
        assert_eq!(episode.state, LaneRecoveryState::Retryable);
        assert_eq!(episode.failure_report_ref, None);
        assert_eq!(lane.latest_report().unwrap().report_seq, report_seq);
        assert_eq!(lane.lane_requests(), start.before);
        assert_eq!(lane.receipts(&answer), 0);
        assert_eq!(lane.pending(), refused);
        assert_eq!(lane.pending_ids(), std::slice::from_ref(&answer));
    }

    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    lane.advance();
    lane.deliver(2).await;

    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "ANSWER-TEXT"), 1, "{texts:?}");
    assert_eq!(
        (
            lane.receipts(&first),
            lane.receipts(&answer),
            lane.receipts(&second)
        ),
        (1, 1, 1)
    );
}

// Given: a finished lane root whose old processes stay unconfirmed
// When: the lead sends an input, then another, and the user presses Continue
// Then: the second is refused again under a new number; Continue delivers both once
#[tokio::test(flavor = "multi_thread")]
async fn a_resend_without_a_confirmable_stop_is_refused_again_then_continue_delivers_both() {
    let lane = finished_lane().await;
    lane.take_launch_record();
    lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.deliver_refused().await;
    let first = lane.pending().refusal.expect("numbered");

    lane.supplement("s2", "SUPPLEMENT-TWO again");
    lane.advance();
    let reason = lane.deliver_refused().await;

    assert!(reason.contains(sdk::STOP_UNCONFIRMED_TAG), "{reason}");
    let second = lane.pending().refusal.expect("numbered");
    assert_ne!(first, second);
    assert_eq!(lane.lane_requests(), start.before);
    lane.assert_report(STOP_UNCONFIRMED);

    let mut events = lane.rig.bus.subscribe();
    assert_eq!(
        press_continue_on(&lane.rig.runtime, lane.root),
        Some(second)
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 1, "{texts:?}");
}

/// The core stops while the drive of `lane` waits on a paused loop: that task and its loop never
/// go on. The returned process is the next core, with the same storage and delivery host.
async fn restart(lane: &Lane, drive: tokio::task::JoinHandle<LaneDeliveryOutcome>) -> Process {
    drive.abort();
    let _ = drive.await;
    next_core(lane)
}

/// A cold restart: the next core, with the same storage and delivery host.
fn next_core(lane: &Lane) -> Process {
    lane.rig.restart_sdk_host();
    let process = lane.rig.next_process(false);
    process.runtime.lane_delivery_test_control(true, None);
    assert!(
        process
            .runtime
            .bind_lane_delivery_host(lane.host.clone())
            .is_none()
    );
    lane.advance();
    process
}

async fn drive_on(process: &Process, lane: &Lane) -> LaneDeliveryOutcome {
    lane.advance();
    process
        .runtime
        .drive_lane_deliveries(&lane.thread)
        .await
        .unwrap()
}

/// Delivers on the next core and checks the one continuation it makes; `unknown` when no proof
/// of a completed turn goes with it.
async fn continue_on(process: &Process, lane: &Lane, start: &Start, unknown: bool) -> Vec<String> {
    let mut events = process.bus.subscribe();
    assert_eq!(
        drive_on(process, lane).await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    assert_continued_with(
        LANE_TOKEN,
        &lane.rig,
        &process.runtime,
        &mut events,
        lane.root,
        start,
        unknown,
    )
    .await
}

// Given: a woken lane root, ended by its own `finish`, whose core stops before the input is
//        received and leaves a checkpoint record with no proof of a completed turn
// When: the next core delivers twice
// Then: the first delivery ends in Error with the input unreceived and nothing sent; the second
//       receives it and continues the root, with no mark of a possible duplicate
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_before_the_receipt_delivers_the_input_again() {
    let lane = finished_lane().await;
    let saved: Value = serde_json::from_str(&stored(&lane.rig, lane.root).config_json).unwrap();
    assert!(
        saved["completed_turn_end"].is_null(),
        "only the finish proves the end: {saved}"
    );
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneRestored);
    let drive = lane.spawn_drive();
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneRestored)
        .await;
    let mut record = stored(&lane.rig, lane.root);
    let mut config: Value = serde_json::from_str(&record.config_json).unwrap();
    assert_eq!(record.terminal_phase, "Checkpoint");

    let process = restart(&lane, drive).await;
    let mut events = process.bus.subscribe();
    // The restore of a Done record saves its proof with the checkpoint. Without it, the next
    // core has only the mark's completion point to take the same input up with.
    config["completed_turn_end"] = Value::Null;
    record.config_json = config.to_string();
    lane.store().upsert_run_context(&record).unwrap();
    drive_on(&process, &lane).await;
    error_reason(&mut events, lane.root).await;
    assert_eq!(lane.receipts(&id), 0);
    assert_eq!(lane.lane_requests(), start.before);

    let texts = continue_on(&process, &lane, &start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(lane.receipts(&id), 1);
}

// Given: the same stop with a record that ends a proven turn
// When: the next core delivers, scans with no new input, and the lead sends again
// Then: the restored turn takes the input and the run ends in Error with nothing sent; the scan
//       does nothing; the next input continues the root with both
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_before_the_receipt_of_a_completed_turn_keeps_the_input_for_the_next() {
    let lane = finished_lane().await;
    end_with_completed_turn(&lane);
    let first = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneRestored);
    let drive = lane.spawn_drive();
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneRestored)
        .await;
    let record = stored(&lane.rig, lane.root);
    let config: Value = serde_json::from_str(&record.config_json).unwrap();
    let messages: Vec<Value> = serde_json::from_str(&record.messages_json).unwrap();
    assert_eq!(record.terminal_phase, "Checkpoint");
    assert_eq!(config["completed_turn_end"], json!(messages.len()));
    assert_eq!(messages.last().unwrap()["role"], "assistant");

    let process = restart(&lane, drive).await;
    let mut events = process.bus.subscribe();
    drive_on(&process, &lane).await;
    error_reason(&mut events, lane.root).await;
    assert_eq!(lane.receipts(&first), 1);
    assert_eq!(lane.lane_requests(), start.before);
    assert_eq!(drive_on(&process, &lane).await, LaneDeliveryOutcome::Empty);

    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    let texts = continue_on(&process, &lane, &start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 1, "{texts:?}");
    assert_eq!((lane.receipts(&first), lane.receipts(&second)), (1, 1));
}

// Given: a woken lane root whose core stops after the receipt and before the summary
// When: the next core recovers, and the lead sends again
// Then: the recovery ends in Error with nothing sent and no second receipt; the next input
//       continues the root with both
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_after_the_receipt_keeps_the_input_for_the_next() {
    let lane = finished_lane().await;
    let first = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneReceived);
    let drive = lane.spawn_drive();
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneReceived)
        .await;
    assert_eq!(lane.receipts(&first), 1);

    let process = restart(&lane, drive).await;
    let mut events = process.bus.subscribe();
    drive_on(&process, &lane).await;
    error_reason(&mut events, lane.root).await;
    assert_eq!(lane.receipts(&first), 1);
    assert_eq!(lane.lane_requests(), start.before);

    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    let texts = continue_on(&process, &lane, &start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 1, "{texts:?}");
    assert_eq!((lane.receipts(&first), lane.receipts(&second)), (1, 1));
}

/// A claim lease that ends while its loop is still paused.
const SHORT_LEASE_NS: i64 = 100_000_000;

/// Drives a delivery whose claim expires while the loop is paused before the receipt.
async fn expire_claim_at_restored(lane: &Lane) {
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneRestored);
    lane.rig
        .runtime
        .lane_delivery_test_control(true, Some(SHORT_LEASE_NS));
    let drive = lane.spawn_drive();
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneRestored)
        .await;
    assert_eq!(
        drive.await.unwrap(),
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::BindingConflict)
    );
    lane.rig.runtime.lane_delivery_test_control(true, None);
}

// Given: a lane root that waits after a refusal, and a resend whose claim expires before the
//        loop receives it, with no other claim
// When: the loop goes on, and the user presses Continue
// Then: nothing is received or sent and the lead is told so; the mark and its number stand;
//       Continue delivers the first input, and the new one arrives once later
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_claim_is_not_received_and_leaves_the_refused_input_to_continue() {
    let lane = finished_lane().await;
    lane.take_launch_record();
    let first = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.deliver_refused().await;
    let refused = lane.pending();
    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    lane.advance();

    expire_claim_at_restored(&lane).await;
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    error_reason(&mut events, lane.root).await;
    sdk::wait_retired().await;

    lane.assert_report(NOT_RECEIVED);
    assert_eq!(lane.pending(), refused);
    assert_eq!(lane.receipts(&second), 0);
    assert_eq!(lane.lane_requests(), start.before);

    let mut events = lane.rig.bus.subscribe();
    assert_eq!(
        press_continue_on(&lane.rig.runtime, lane.root),
        refused.refusal
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 0, "{texts:?}");
    assert_eq!(lane.receipts(&first), 1);

    let mut events = lane.rig.bus.subscribe();
    lane.advance();
    assert_eq!(
        lane.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-TWO").count(), 1);
    assert_eq!(lane.receipts(&second), 1);
}

// Given: a resend whose claim A expires before the loop receives, and whose notice is claimed
//        again (claim B) while the same loop is still paused
// When: the loop goes on
// Then: A commits and confirms nothing; B's commit, mark and result are its own; one summary
#[tokio::test(flavor = "multi_thread")]
async fn a_reclaimed_input_is_received_under_the_claim_that_holds_it() {
    let (lane, start, first, refused) = refused_then_confirmable().await;
    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    lane.advance();
    let report_seq = lane.latest_report().unwrap().report_seq;

    expire_claim_at_restored(&lane).await;
    // A has ended, B is not registered.
    assert_eq!(lane.receipts(&second), 0);
    assert_eq!(lane.pending(), refused);
    assert_eq!(lane.latest_report().unwrap().report_seq, report_seq);

    lane.advance();
    // One poll registers B with the live root: it runs up to the wait for the loop's receipt.
    let mut claim_b = Box::pin(lane.rig.runtime.drive_lane_deliveries(&lane.thread));
    assert!(futures_util::poll!(claim_b.as_mut()).is_pending());
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneReceived);
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneReceived)
        .await;
    assert_eq!(lane.receipts(&second), 1);
    let completed = lane.pending();
    assert_eq!(
        completed.input.prompt_id,
        format!("lane-notification:{second}")
    );
    assert!(!completed.input.text_digest.is_empty());

    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneReceived);
    assert_eq!(
        claim_b.await.unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    assert_eq!(lane.receipts(&second), 1);
    assert_eq!(lane.latest_report().unwrap().report_seq, report_seq);
    let episode = lane
        .store()
        .active_lane_recovery(lane.thread.clone())
        .unwrap();
    assert!(episode.is_none_or(|episode| episode.attempts == 0));
    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 1, "{texts:?}");
    assert_eq!(lane.receipts(&first), 1);
}

// Given: a woken lane root paused before the receipt
// When: the destination moves to a new epoch
// Then: the old claim receives nothing and the lead is told so; the next claim continues the
//       root with the input once
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_epoch_change_before_the_receipt_delivers_on_the_next_claim() {
    let lane = finished_lane().await;
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneRestored);
    let drive = lane.spawn_drive();
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneRestored)
        .await;
    let destination = lane
        .store()
        .lane_delivery_destination(lane.thread.clone())
        .unwrap()
        .unwrap();
    lane.store()
        .bind_lane_delivery_destination(
            lane.thread.clone(),
            destination.epoch,
            destination.owner.unwrap(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    error_reason(&mut events, lane.root).await;
    drive.await.unwrap();
    sdk::wait_retired().await;
    lane.assert_report(NOT_RECEIVED);
    assert_eq!(lane.receipts(&id), 0);
    assert_eq!(lane.lane_requests(), start.before);

    lane.advance();
    lane.deliver(1).await;
    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(lane.receipts(&id), 1);
}

/// A woken lane root is paused before the receipt and `change` is made: the receipt receives
/// nothing and keeps the reservation, the next wake is refused with `reason`, and the user's
/// Continue then continues the root, to which the input is delivered once.
async fn judged_again_at_the_receipt(change: impl FnOnce(&Lane), reason: &str) -> Lane {
    let lane = finished_lane().await;
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneRestored);
    let drive = lane.spawn_drive();
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneRestored)
        .await;
    change(&lane);
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    error_reason(&mut events, lane.root).await;
    assert_eq!(
        drive.await.unwrap(),
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::BindingConflict)
    );
    sdk::wait_retired().await;
    lane.assert_report(NOT_RECEIVED);
    lane.assert_nothing_continued(&start, &id);
    let reserved = lane.pending();
    assert_eq!(reserved.input.prompt_id, format!("lane-notification:{id}"));
    assert_eq!(reserved.input.text_digest, "");

    lane.advance();
    lane.drive_refused(&start, &id).await;
    lane.assert_refusal_report(reason);
    assert_eq!(lane.pending(), reserved);

    let mut events = lane.rig.bus.subscribe();
    press_continue_on(&lane.rig.runtime, lane.root);
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    assert_eq!(lane.receipts(&id), 0);
    let texts = lane.continued_then_delivered(&start, false, 1).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 0, "{texts:?}");
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-ONE").count(), 1);
    assert_eq!(lane.receipts(&id), 1);
    lane
}

/// A woken lane root paused before the receipt, whose input `withdraw` then withdraws; the user
/// presses Continue, and a brief revision under `report_policy` follows. Returns the lane.
async fn withdrawn_before_the_receipt(
    withdraw: impl FnOnce(&Lane) -> Option<u64>,
    report_policy: event_bus::LanePolicy,
) -> Lane {
    let lane = finished_lane().await;
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.gate.arm(FinishedLaneBoundary::FinishedLaneRestored);
    let drive = lane.spawn_drive();
    lane.gate
        .reached(FinishedLaneBoundary::FinishedLaneRestored)
        .await;
    assert_eq!(withdraw(&lane), Some(1));
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    error_reason(&mut events, lane.root).await;
    assert_eq!(
        drive.await.unwrap(),
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::BindingConflict)
    );
    sdk::wait_retired().await;
    lane.assert_report(NOT_RECEIVED);
    lane.assert_nothing_continued(&start, &id);
    let reserved = lane.pending();
    assert_eq!(reserved.input.prompt_id, format!("lane-notification:{id}"));
    assert_eq!(reserved.input.text_digest, "");
    assert_eq!(
        lane.delivery(1),
        Some(runtime::lane_instructions::LaneInstructionDelivery::Withdrawn)
    );

    lane.advance();
    let report_seq = lane.latest_report().map(|report| report.report_seq);
    assert_eq!(lane.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(
        lane.latest_report().map(|report| report.report_seq),
        report_seq
    );
    lane.assert_nothing_continued(&start, &id);

    let mut events = lane.rig.bus.subscribe();
    press_continue_on(&lane.rig.runtime, lane.root);
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    lane.instruct(
        "r1",
        LaneInstructionAction::ReviseBrief {
            brief: event_bus::LaneBrief {
                report_policy,
                ..brief(format!("{LANE_TOKEN} REVISION-AFTER-CLOSE"))
            },
        },
    );
    let texts = lane.continued_then_delivered(&start, false, 1).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 0, "{texts:?}");
    let wire = lane.latest_wire();
    assert_eq!(wire.matches("REVISION-AFTER-CLOSE").count(), 1, "{wire}");
    assert_eq!(wire.matches("SUPPLEMENT-ONE").count(), 0, "{wire}");
    assert_eq!(lane.receipts(&id), 0);
    lane
}

// Given: a woken lane root paused before the receipt
// When: a person closes the lane, which withdraws the input, and the user then presses Continue
// Then: nothing is received or sent for it, the next drive has nothing to deliver, Continue
//       sends only its own input, and a later brief revision arrives on the turn after the boundary
#[tokio::test(flavor = "multi_thread")]
async fn a_close_before_the_receipt_is_judged_again_and_receives_nothing() {
    let lane = withdrawn_before_the_receipt(
        |lane| {
            lane.close_by_person();
            lane.withdrawn_by_current_close()
        },
        event_bus::LanePolicy::Attached,
    )
    .await;
    assert!(!lane.listed().closed, "a changed brief lifts the close");
}

// Given: the same pause
// When: a person changes the lane's policy, which withdraws the input
// Then: the same
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_change_that_withdraws_before_the_receipt_sends_nothing_of_the_input() {
    withdrawn_before_the_receipt(Lane::change_policy, event_bus::LanePolicy::Summary).await;
}

// Given: a woken lane root paused before the receipt
// When: its input is left behind the lane's management revision
// Then: the same, with the input judged stale
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_change_before_the_receipt_is_judged_again_and_receives_nothing() {
    judged_again_at_the_receipt(
        |lane| lane.leave_stale_by_sql(&lane.pending_ids(), true),
        LANE_STALE,
    )
    .await;
}

// Given: a finished lane root, an instruction of its lead left behind the lane's management
//        revision, and a second instruction of the same lead
// When: the delivery is driven, and the user then presses Continue
// Then: the wake is refused as stale with both left unreceived; after Continue the two arrive one
//       per delivery, the earlier first, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_queued_instruction_refuses_the_wake_until_continue_delivers_in_order() {
    let lane = finished_lane().await;
    let first = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    lane.leave_stale_by_sql(std::slice::from_ref(&first), true);
    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    let start = lane.start();

    lane.drive_refused(&start, &second).await;
    lane.assert_refusal_report(LANE_STALE);
    let mut unreceived = lane.pending_ids();
    unreceived.sort();
    let mut both = [first.clone(), second.clone()];
    both.sort();
    assert_eq!(unreceived, both);

    let mut events = lane.rig.bus.subscribe();
    press_continue_on(&lane.rig.runtime, lane.root);
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    lane.continued_then_delivered(&start, false, 1).await;
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-ONE").count(), 1);
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-TWO").count(), 0);
    assert_eq!((lane.receipts(&first), lane.receipts(&second)), (1, 0));

    lane.advance();
    lane.deliver(1).await;
    let wire = lane.latest_wire();
    assert_eq!(wire.matches("SUPPLEMENT-ONE").count(), 1, "{wire}");
    assert_eq!(wire.matches("SUPPLEMENT-TWO").count(), 1, "{wire}");
    assert!(
        wire.find("SUPPLEMENT-ONE") < wire.find("SUPPLEMENT-TWO"),
        "{wire}"
    );
    assert_eq!((lane.receipts(&first), lane.receipts(&second)), (1, 1));
}

// Given: a finished lane root, an instruction of its lead that a policy change then withdraws,
//        and a later instruction of the same lead
// When: the delivery is driven
// Then: the later one continues the root under the full cache gate, and the earlier one is
//       neither received nor sent
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_change_withdraws_the_earlier_instruction_and_the_later_one_continues_the_root() {
    let lane = finished_lane().await;
    let first = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    lane.change_policy();
    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    let start = lane.start();

    lane.deliver(1).await;

    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 0, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 1, "{texts:?}");
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-ONE").count(), 0);
    assert_eq!((lane.receipts(&first), lane.receipts(&second)), (0, 1));
}

// Given: a finished lane root whose lane a person closed, and then an instruction of its lead
// When: the delivery is driven, and the user then presses Continue
// Then: the instruction is withdrawn at acceptance, so nothing wakes the root; Continue sends
//       only its own input, the instruction never arrives and the close still stands
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_lane_root_is_not_woken_by_its_lead_until_continue() {
    let lane = finished_lane().await;
    lane.close_by_person();
    let id = lane.supplement_withdrawn_at_acceptance("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    let report_seq = lane.latest_report().map(|report| report.report_seq);
    assert_eq!(lane.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(
        lane.latest_report().map(|report| report.report_seq),
        report_seq
    );
    lane.assert_nothing_continued(&start, &id);

    let mut events = lane.rig.bus.subscribe();
    press_continue_on(&lane.rig.runtime, lane.root);
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    // Before the turn after the boundary: that one is a message of the user, which reopens
    // the lane like any user input.
    assert!(lane.listed().closed, "Continue leaves the close standing");
    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 0, "{texts:?}");
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-ONE").count(), 0);
    assert_eq!(lane.receipts(&id), 0);
}

// Given: an instruction left pending on a closed lane, as a close made before closes withdrew
//        instructions would leave it
// When: the delivery is driven, and the user then presses Continue
// Then: the wake is refused as closed; after Continue the instruction arrives once and the close
//       still stands
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_lane_root_with_a_pre_update_pending_instruction_is_not_woken_until_continue() {
    let lane = finished_lane().await;
    lane.close_by_person();
    let id = lane.supplement_withdrawn_at_acceptance("s1", "SUPPLEMENT-ONE keep going");
    let restored = rusqlite::Connection::open(lane.rig.dir.path().join("sdk-e2e.db"))
        .unwrap()
        .execute(
            "UPDATE lane_notifications SET state='pending' WHERE notification_id=?1",
            [&id],
        )
        .unwrap();
    assert_eq!(restored, 1);
    let start = lane.start();

    lane.drive_refused(&start, &id).await;
    lane.assert_refusal_report(LANE_CLOSED);

    let mut events = lane.rig.bus.subscribe();
    press_continue_on(&lane.rig.runtime, lane.root);
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    lane.continued_then_delivered(&start, false, 1).await;
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-ONE").count(), 1);
    assert_eq!(lane.receipts(&id), 1);
    assert!(
        lane.listed().closed,
        "an instruction does not reopen the lane"
    );
}

// Given: a finished lane root with an instruction of its lead, and a person then detaches the lane
// When: the delivery is driven, and the user then presses Continue
// Then: the wake is refused and counted with no report, as there is no lead; after Continue the
//       instruction arrives once
#[tokio::test(flavor = "multi_thread")]
async fn a_detached_lane_root_is_not_woken_by_an_earlier_instruction_until_continue() {
    let lane = finished_lane().await;
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    lane.detach_by_person();
    lane.leave_stale_by_sql(std::slice::from_ref(&id), false);
    let start = lane.start();
    let report_seq = lane.latest_report().map(|report| report.report_seq);

    lane.drive_refused(&start, &id).await;
    assert_eq!(
        lane.latest_report().map(|report| report.report_seq),
        report_seq
    );
    let episode = lane
        .store()
        .active_lane_recovery(lane.thread.clone())
        .unwrap()
        .expect("the claim's episode");
    assert_eq!(episode.attempts, 1);
    assert_eq!(episode.failure_report_ref, None);

    let mut events = lane.rig.bus.subscribe();
    press_continue_on(&lane.rig.runtime, lane.root);
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    lane.continued_then_delivered(&start, false, 1).await;
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-ONE").count(), 1);
    assert_eq!(lane.receipts(&id), 1);
}

// Given: a finished lane root with an instruction of its lead, which a detach then withdraws
// When: the delivery is driven, and the user then presses Continue
// Then: nothing wakes the root, and Continue continues it under the full cache gate without the
//       instruction
#[tokio::test(flavor = "multi_thread")]
async fn a_detached_lane_root_never_receives_the_instruction_the_detach_withdrew() {
    let lane = finished_lane().await;
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    lane.detach_by_person();
    assert_eq!(
        lane.delivery(1),
        Some(runtime::lane_instructions::LaneInstructionDelivery::Withdrawn)
    );
    let start = lane.start();
    assert_eq!(lane.drive().await, LaneDeliveryOutcome::Empty);
    lane.assert_nothing_continued(&start, &id);

    lane.continue_by_continue().await;

    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-ONE").count(), 0);
    assert_eq!(lane.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(lane.receipts(&id), 0);
}

/// Drives a delivery to a lane root that waits for an explicit input, which is refused as stale:
/// unlike a delivery with no lead input it counts, and the mark stays as it was.
async fn counted_as_stale(lane: &Lane, start: &Start, id: &str, refused: &sdk::PendingView) {
    lane.advance();
    let mut events = lane.rig.bus.subscribe();
    lane.drive_refused(start, id).await;
    let (seen, lag) = events.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert!(
        !seen.iter().any(|event| matches!(
            &event.kind,
            EventKind::Diagnostic(diagnostic) if diagnostic.code == AWAITS_INPUT
        )),
        "{seen:?}"
    );
    let episode = lane
        .store()
        .active_lane_recovery(lane.thread.clone())
        .unwrap()
        .expect("the claim's episode");
    assert_eq!(episode.attempts, 1);
    assert!(episode.failure_report_ref.is_some());
    lane.assert_refusal_report(LANE_STALE);
    assert_eq!(&lane.pending(), refused);
}

// Given: a lane root that waits for an explicit input, and a further instruction of its lead that
//        a policy change then made stale
// When: the delivery is driven
// Then: it is refused as stale and counted
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_instruction_counts_against_a_waiting_lane_root() {
    let (lane, start, _, refused) = refused_then_confirmable().await;
    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    lane.leave_stale_by_sql(&lane.pending_ids(), true);

    counted_as_stale(&lane, &start, &second, &refused).await;
}

// Given: a lane root that waits for an explicit input, and an answer of its lead whose question
//        no longer decodes
// When: the delivery is driven
// Then: it is not proven to be anything else, so it is refused as stale and counted
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_answer_counts_against_a_waiting_lane_root() {
    let (lane, start, _, refused) = refused_then_confirmable().await;
    let question = lane.ask(event_bus::lane::LaneDeliveryBinding::Bound);
    lane.decide(
        &question,
        LaneGroupAction::Answer {
            answers: vec![(question.id.clone(), "ANSWER-TEXT scope A".into())],
            origin: event_bus::AnswerOrigin::LaneLead {
                run_id: lane.lead.to_string(),
                thread_id: LEAD_THREAD.into(),
            },
        },
    );
    let [answer] = <[String; 1]>::try_from(lane.pending_ids()).expect("the answer notice");
    // A question stored before groups existed does not decode.
    let changed = rusqlite::Connection::open(lane.rig.dir.path().join("sdk-e2e.db"))
        .unwrap()
        .execute(
            "UPDATE user_questions SET payload=json_remove(payload,'$.group_id') WHERE id=?1",
            [&question.id],
        )
        .unwrap();
    assert_eq!(changed, 1);
    assert!(matches!(
        lane.rig.runtime.user_question(&question.id),
        Ok(None)
    ));

    counted_as_stale(&lane, &start, &answer, &refused).await;
}

// Given: a lane root that waits after a refusal, a resend whose claim A expires before the loop
//        receives, then a policy change, and the notice claimed again (claim B) while the same
//        loop is still paused
// When: the loop goes on, and the user then presses Continue
// Then: B is judged by its own notices and receives nothing; the refused mark stands; Continue
//       takes the first input up and the second is delivered once to the continued root
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_registered_after_a_policy_change_is_judged_by_its_own_notices() {
    // The stop record stays away: the Continue below confirms the refusal the user was shown,
    // which a record that changed since then would void.
    let lane = finished_lane().await;
    lane.take_launch_record();
    let first = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.deliver_refused().await;
    let refused = lane.pending();
    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    lane.advance();
    expire_claim_at_restored(&lane).await;
    lane.leave_stale_by_sql(&lane.pending_ids(), true);

    lane.advance();
    // One poll registers B with the live root: it runs up to the wait for the loop's receipt.
    let mut claim_b = Box::pin(lane.rig.runtime.drive_lane_deliveries(&lane.thread));
    assert!(futures_util::poll!(claim_b.as_mut()).is_pending());
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    assert_eq!(
        claim_b.await.unwrap(),
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::BindingConflict)
    );
    error_reason(&mut events, lane.root).await;
    sdk::wait_retired().await;
    lane.assert_report(NOT_RECEIVED);
    lane.assert_nothing_continued(&start, &second);
    assert_eq!(lane.pending(), refused);

    let mut events = lane.rig.bus.subscribe();
    assert_eq!(
        press_continue_on(&lane.rig.runtime, lane.root),
        refused.refusal
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    let texts = lane.continued_then_delivered(&start, false, 1).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 0, "{texts:?}");
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-TWO").count(), 1);
    assert_eq!((lane.receipts(&first), lane.receipts(&second)), (1, 1));
}

// Given: a lane root that waits after a refusal with a received instruction, and a resend whose
//        claim expires before the loop receives it
// When: a person changes the policy, the loop goes on, and the user presses Continue
// Then: only the unreceived input is withdrawn; Continue takes the received one up under the
//       full cache gate and the withdrawn one never reaches the wire
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_change_after_an_expired_claim_withdraws_only_the_unreceived_input() {
    let lane = finished_lane().await;
    lane.take_launch_record();
    let first = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.deliver_refused().await;
    let refused = lane.pending();
    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    lane.advance();
    expire_claim_at_restored(&lane).await;
    lane.change_policy();

    lane.advance();
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    error_reason(&mut events, lane.root).await;
    sdk::wait_retired().await;
    lane.assert_nothing_continued(&start, &second);
    assert_eq!(lane.pending(), refused);
    assert_eq!(
        lane.delivery(2),
        Some(runtime::lane_instructions::LaneInstructionDelivery::Withdrawn)
    );
    assert_eq!(lane.drive().await, LaneDeliveryOutcome::Empty);

    let mut events = lane.rig.bus.subscribe();
    assert_eq!(
        press_continue_on(&lane.rig.runtime, lane.root),
        refused.refusal
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 0, "{texts:?}");
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-TWO").count(), 0);
    assert_eq!((lane.receipts(&first), lane.receipts(&second)), (1, 0));
}

impl Lane {
    fn listed(&self) -> storage::lanes::LaneListItem {
        self.store()
            .lane_list(storage::lanes::LaneListRequest {
                lead_thread_id: LEAD_THREAD.into(),
                policy: None,
                cursor: None,
                limit: 10,
                include_closed: true,
            })
            .unwrap()
            .items
            .remove(0)
    }

    /// The notices `ids` as a management change left them in a build that restamped queued
    /// instructions instead of withdrawing them: pending and carried to the lane's revision,
    /// which `bump` raises first. The revision each was accepted under stays.
    fn leave_stale_by_sql(&self, ids: &[String], bump: bool) {
        let lane = format!("lane_id='{}'", self.lane_id);
        let revision = format!("(SELECT management_revision FROM lanes WHERE {lane})");
        let raise = if bump {
            format!("UPDATE lanes SET management_revision=management_revision+1 WHERE {lane};")
        } else {
            String::new()
        };
        assert!(!ids.is_empty(), "a notice to leave behind");
        let named = ids
            .iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        self.store()
            .execute_batch_for_test(&format!(
                "{raise}
                 UPDATE lane_notifications SET state='pending', management_revision={revision},
                     payload=json_set(payload,'$.management_revision',{revision})
                 WHERE notification_id IN ({named});"
            ))
            .unwrap();
    }

    /// A person changes the lane's policy, which raises its management revision. Returns the
    /// count of instructions the change withdrew.
    fn change_policy(&self) -> Option<u64> {
        let revision = self.record().management_revision;
        self.rig
            .runtime
            .set_lane_policy(
                runtime::lane_management::LaneManagementContext::User(
                    runtime::lane_management::LaneHumanContext,
                ),
                LaneManagementRequest {
                    operation_id: format!("policy-{revision}"),
                    lane_id: self.lane_id.clone(),
                    expected_management_revision: revision,
                    action: LaneManagementAction::SetPolicy {
                        policy: ManagedLanePolicy::Summary,
                    },
                },
            )
            .unwrap()
            .operation
            .withdrawn_instructions
    }

    fn close_by_person(&self) {
        let listed = self.listed();
        self.rig
            .runtime
            .close_lane_from_host(
                runtime::lane_management::LaneHumanContext,
                runtime::lane_close::HumanLaneCloseRequest {
                    lane_id: self.lane_id.clone(),
                    ready_seq: None,
                    expected_management_revision: listed.management_revision,
                    expected_request_revision: listed.request_revision,
                    discard: true,
                    note: "done with it".into(),
                    surface: "test".into(),
                    client_id: None,
                },
            )
            .unwrap();
        assert!(self.listed().closed);
    }

    fn withdrawn_by_current_close(&self) -> Option<u64> {
        self.store()
            .current_lane_close(self.lane_id.clone())
            .unwrap()
            .expect("a close stands")
            .withdrawn_instructions
    }

    fn delivery(&self, seq: u64) -> Option<runtime::lane_instructions::LaneInstructionDelivery> {
        self.store()
            .lane_instruction_delivery(&self.lane_id, seq)
            .unwrap()
    }

    /// The lead's `lane_send` to a closed lane. The notice never enters the pending inbox, so
    /// its ID comes from the accepted operation.
    fn supplement_withdrawn_at_acceptance(&self, operation: &str, message: &str) -> String {
        let lane = self.record();
        let outcome = self
            .rig
            .runtime
            .send_lane_instruction(
                self.lead,
                LaneInstructionRequest {
                    operation_id: operation.into(),
                    lane_id: self.lane_id.clone(),
                    expected_management_revision: lane.management_revision,
                    expected_brief_revision: lane.brief_revision,
                    action: LaneInstructionAction::Supplement {
                        message: message.into(),
                    },
                },
            )
            .unwrap();
        assert!(outcome.operation.withdrawn_by_close.is_some());
        assert_eq!(
            outcome.delivery,
            Some(runtime::lane_instructions::LaneInstructionDelivery::Withdrawn)
        );
        outcome.operation.notification_id.expect("a stored notice")
    }

    fn detach_by_person(&self) {
        self.rig
            .runtime
            .detach_lane(
                runtime::lane_management::LaneManagementContext::User(
                    runtime::lane_management::LaneHumanContext,
                ),
                LaneManagementRequest {
                    operation_id: "detach".into(),
                    lane_id: self.lane_id.clone(),
                    expected_management_revision: self.record().management_revision,
                    action: LaneManagementAction::Detach,
                },
            )
            .unwrap();
        assert_eq!(self.record().lead_thread_id, None);
    }

    /// Nothing was received, sent, summarized or charged since `start`.
    fn assert_nothing_continued(&self, start: &Start, id: &str) {
        assert_eq!(self.receipts(id), 0);
        assert_eq!(self.lane_requests(), start.before);
        assert_eq!(
            stored_checkpoints(&self.rig, self.root).len(),
            start.checkpoints
        );
        assert!(!allowance_used(&self.rig, self.root));
    }

    /// Drives a delivery whose wake is refused before anything is reserved or received: the
    /// mark of the run, or its absence, stays too.
    async fn drive_refused(&self, start: &Start, id: &str) {
        let mark = sdk::pending_of(&self.root.to_string()).unwrap();
        assert_eq!(
            self.drive().await,
            LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
        );
        self.assert_nothing_continued(start, id);
        assert_eq!(sdk::pending_of(&self.root.to_string()).unwrap(), mark);
    }

    /// The lead's Failed report quotes `reason` whole within its preview and asks no person.
    fn assert_refusal_report(&self, reason: &str) {
        let report = self.latest_report().expect("a report");
        assert_eq!(report.status, event_bus::LaneStatus::Failed);
        assert!(!report.needs_human, "{report:?}");
        let shown = report.summary.find(reason).expect("the whole reason");
        assert!(shown + reason.len() <= 256, "{}", report.summary);
    }

    /// [`Self::assert_continued`] where the turn after the boundary is the next lane delivery,
    /// so that no message of the user comes between.
    async fn continued_then_delivered(
        &self,
        start: &Start,
        unknown: bool,
        notifications: usize,
    ) -> Vec<String> {
        let (texts, listed, instructions) = assert_continued_boundary(
            LANE_TOKEN,
            &self.rig,
            &self.rig.runtime,
            self.root,
            start,
            unknown,
        );
        self.advance();
        self.deliver(notifications).await;
        assert_next_turn(LANE_TOKEN, &self.rig, start, &listed, &instructions);
        self.assert_lead_not_asked();
        texts
    }

    /// The lead's notices that a person stepped into the lane.
    fn interventions(&self) -> usize {
        self.store()
            .lane_inbox(LEAD_THREAD.into(), String::new())
            .unwrap()
            .into_iter()
            .filter(|notice| {
                matches!(
                    notice.kind,
                    event_bus::lane::LaneNotificationKind::Intervention { .. }
                )
            })
            .count()
    }

    /// Presses Continue on the finished root and checks the one continuation it makes, which
    /// is no input of the user to the lane or its lead.
    async fn continue_by_continue(&self) {
        let start = self.start();
        let user = UserWrites::of(&self.rig, self.root);
        let interventions = self.interventions();
        let mut events = self.rig.bus.subscribe();
        press_continue_on(&self.rig.runtime, self.root);
        until_phase(&mut events, self.root, AgentRunPhase::Waiting).await;
        assert_eq!(UserWrites::of(&self.rig, self.root), user);
        assert_eq!(self.interventions(), interventions);
        assert_eq!(saved_blocks(&self.rig, self.root, CONTINUE_TEXT), 1);
        let texts = self.assert_continued(&start, false).await;
        assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
    }
}

// Given: a finished lane root whose lane a person closed
// When: its user presses Continue on the root
// Then: it continues from one host summary with the fixed input, under the full cache gate; no
//       input of the user is written and the lead is not told of an intervention
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_continues_a_closed_lane_root() {
    let lane = finished_lane().await;
    lane.rig
        .runtime
        .close_lane_from_host(
            runtime::lane_management::LaneHumanContext,
            runtime::lane_close::HumanLaneCloseRequest {
                lane_id: lane.lane_id.clone(),
                ready_seq: None,
                expected_management_revision: lane.listed().management_revision,
                expected_request_revision: lane.listed().request_revision,
                discard: true,
                note: "done with it".into(),
                surface: "test".into(),
                client_id: None,
            },
        )
        .unwrap();
    assert!(lane.listed().closed);

    lane.continue_by_continue().await;
}

// Given: a finished lane root whose lane a person detached from its lead
// When: its user presses Continue on the root
// Then: the same
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_continues_a_detached_lane_root() {
    let lane = finished_lane().await;
    lane.rig
        .runtime
        .detach_lane(
            runtime::lane_management::LaneManagementContext::User(
                runtime::lane_management::LaneHumanContext,
            ),
            storage::lane_management::LaneManagementRequest {
                operation_id: "detach".into(),
                lane_id: lane.lane_id.clone(),
                expected_management_revision: lane.record().management_revision,
                action: storage::lane_management::LaneManagementAction::Detach,
            },
        )
        .unwrap();
    assert_eq!(lane.record().lead_thread_id, None);

    lane.continue_by_continue().await;
}

// Given: a finished lane root that received a lead instruction and was then refused for an
//        unconfirmed stop, and a core restart after which the stop can be confirmed
// When: its user presses Continue on the root
// Then: the received input is kept as it was, with its receipt, and the fixed input follows it;
//       both reach the model once, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_takes_up_a_pending_lane_input_after_a_restart() {
    let lane = finished_lane().await;
    let (launch, bytes) = lane.take_launch_record();
    let first = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    lane.deliver_refused().await;
    let receipt = [format!("lane-notification:{first}")];
    let received = lane.store().host_input_receipts(&receipt).unwrap();
    assert_eq!(received.len(), 1);

    lane.rig.restart_sdk_host();
    let process = lane.rig.next_process(false);
    std::fs::write(&launch, &bytes).unwrap();
    let mut events = process.bus.subscribe();
    assert_eq!(press_continue_on(&process.runtime, lane.root), None);
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;

    assert_eq!(
        lane.store().host_input_receipts(&receipt).unwrap(),
        received
    );
    let texts = assert_continued_with(
        LANE_TOKEN,
        &lane.rig,
        &process.runtime,
        &mut events,
        lane.root,
        &start,
        false,
    )
    .await;
    let text = texts.join("\n");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 1, "{text}");
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{text}");
    assert!(
        text.find("SUPPLEMENT-ONE").unwrap() < text.find(CONTINUE_TEXT).unwrap(),
        "{text}"
    );
}

// Given: a finished lane root left with the empty-digest reservation of a wake whose claim
//        expired before the loop received it
// When: its user presses Continue on the root
// Then: the fixed input takes the reservation over and continues the root, under the full cache
//       gate; the lane input is not received by it
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_replaces_an_empty_reservation() {
    let lane = finished_lane().await;
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    expire_claim_at_restored(&lane).await;
    let mut events = lane.rig.bus.subscribe();
    lane.gate
        .release(FinishedLaneBoundary::FinishedLaneRestored);
    error_reason(&mut events, lane.root).await;
    sdk::wait_retired().await;
    assert_eq!(lane.pending().input.text_digest, "");

    let mut events = lane.rig.bus.subscribe();
    press_continue_on(&lane.rig.runtime, lane.root);
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;

    assert_eq!(lane.receipts(&id), 0);
    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 0, "{texts:?}");
}

/// The reason a lead input gets for a finished lane root with no proven completed turn.
const UNSETTLED: &str = "this run was served by the Claude Agent SDK backend and has finished without a turn proven complete, so a lead input cannot continue it; the user must press Continue or send a message on the root (nothing was sent now)";

// Given: a finished lane root whose saved record says it ended in Error
// When: its lead sends a supplement and the delivery is driven, and its user then presses Continue
// Then: the lead input is refused with the fixed reason before it is reserved or received, nothing
//       is sent and the lead's Failed report asks no person; after the user's Continue, whose
//       summary marks a possible duplicate, the pending input reaches the model once
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_input_does_not_continue_a_lane_root_that_ended_in_error() {
    let lane = finished_lane().await;
    let mut record = stored(&lane.rig, lane.root);
    record.terminal_phase = "Error".into();
    lane.store().upsert_run_context(&record).unwrap();
    let id = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();

    assert_eq!(
        lane.drive().await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
    );

    assert_eq!(lane.receipts(&id), 0);
    assert_eq!(sdk::pending_of(&lane.root.to_string()).unwrap(), None);
    assert_eq!(lane.lane_requests(), start.before);
    assert_eq!(
        stored_checkpoints(&lane.rig, lane.root).len(),
        start.checkpoints
    );
    let report = lane.latest_report().expect("a report");
    assert_eq!(report.status, event_bus::LaneStatus::Failed);
    assert!(!report.needs_human, "{report:?}");
    let shown = report.summary.find(UNSETTLED).expect("the whole reason");
    assert!(shown + UNSETTLED.len() <= 256, "{}", report.summary);

    let mut events = lane.rig.bus.subscribe();
    press_continue_on(&lane.rig.runtime, lane.root);
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    let texts = lane.assert_continued(&start, true).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-ONE"), 0, "{texts:?}");

    lane.advance();
    lane.deliver(1).await;
    assert_eq!(lane.receipts(&id), 1);
    assert_eq!(lane.latest_wire().matches("SUPPLEMENT-ONE").count(), 1);
}

// Given: a finished lane root continued once by its lead's supplement, whose turn failed
// When: the lead sends another supplement, then the user sends a message whose turn ends with the
//       root's own `finish`, and the delivery is driven again
// Then: the second input is refused while the allowance is used; the finished turn gives it back
//       and the input then starts a second boundary, with no mark of a possible duplicate
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_input_continues_again_after_a_turn_that_ended_with_finish() {
    let lane = finished_lane().await;
    // An explicit model keeps the refused request from cooling the role chain down.
    let mut record = stored(&lane.rig, lane.root);
    let mut config: Value = serde_json::from_str(&record.config_json).unwrap();
    config["model_preference"] = serde_json::to_value(run_config().model_preference).unwrap();
    record.config_json = config.to_string();
    lane.store().upsert_run_context(&record).unwrap();
    // The turn asks a question, and the request with that call's result is the one refused.
    let first = lane.supplement("s1", "SUPPLEMENT-ONE [ask-one-question]");
    lane.rig
        .mock
        .rate_limit_response(lane.rig.mock.requests().len() + 2);
    lane.deliver_refused().await;
    assert_eq!(lane.receipts(&first), 1);
    assert!(allowance_used(&lane.rig, lane.root));
    assert_eq!(lane.rig.copy_of(lane.root), None, "no session is recorded");

    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    lane.advance();
    assert_eq!(
        lane.drive().await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::RestoreFailed)
    );
    assert_eq!(lane.receipts(&second), 0);

    let mut events = lane.rig.bus.subscribe();
    lane.rig
        .runtime
        .continue_goal(
            lane.root,
            r#"USER-INPUT [call-tool:finish:{"result":"done again"}]"#.into(),
            run_config(),
        )
        .unwrap();
    until_phase(&mut events, lane.root, AgentRunPhase::Done).await;
    lane.rig.runtime.wait(lane.root).await.unwrap();
    sdk::wait_retired().await;
    assert!(!allowance_used(&lane.rig, lane.root));

    let start = lane.start();
    lane.advance();
    lane.deliver(1).await;
    assert_eq!(lane.receipts(&second), 1);
    assert!(
        !allowance_used(&lane.rig, lane.root),
        "the second boundary's turn completed"
    );
    let texts = lane.assert_continued(&start, false).await;
    assert_eq!(occurrences(&texts, "SUPPLEMENT-TWO"), 1, "{texts:?}");
}

/// A reply of the scripted model that calls the host tool `name`.
fn call(id: &str, name: &str, input: Value) -> Vec<Value> {
    vec![json!({"type":"tool_use","id":id,"name":format!("mcp__evorch__{name}"),"input":input})]
}

/// A reply of the scripted model that ends its turn.
fn say(text: &str) -> Vec<Value> {
    vec![json!({"type":"text","text":text})]
}

/// The first request of a lane input's boundary (B): one host text that holds `input` and says
/// once whose the inputs are, no call of the history, the same catalog on both sides of the
/// boundary and in the new session's own listing, and one more checkpoint with no finding.
fn assert_lane_boundary(
    lane: &Lane,
    runtime: &runtime::AgentRuntime,
    start: &Start,
    input: &str,
) -> Recorded {
    let requests = requests_with(&lane.rig, LANE_TOKEN);
    let b = requests[start.before].clone();
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);
    let wire = b.body["messages"].to_string();
    assert!(
        !wire.contains("tool_use") && !wire.contains("tool_result"),
        "{wire}"
    );
    let texts = host_first_input_texts(&b);
    assert_eq!(occurrences(&texts, input), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, NOT_FROM_USER_NOTICE), 1, "{texts:?}");
    assert!(!texts.join("\n").contains("結果不明"), "{texts:?}");
    assert_eq!(
        stored_checkpoints(&lane.rig, lane.root).len(),
        start.checkpoints + 1
    );
    let copy = lane
        .rig
        .copy_of(lane.root)
        .expect("the new session's record");
    let binding = binding_of(&copy);
    assert_eq!(binding["transition"]["method"], "host_summary");
    assert_eq!(binding["transition"]["finding"], Value::Null);
    assert_eq!(
        wire_catalog(&requests[start.before - 1]),
        wire_catalog(&b),
        "the CLI sends the host's catalog on both sides of the boundary"
    );
    let listed = mcp_tools(&host_tools_in(runtime, lane.root));
    assert_session_catalog(&copy, binding["session_id"].as_str().unwrap(), &listed, &b);
    b
}

/// The turn after B, asked for by the result of its `read` of `path`: it keeps what the host
/// owns, reuses B's input and pairs the call with its one result.
fn assert_follow_up(lane: &Lane, start: &Start, b: &Recorded, path: &str) {
    let requests = requests_with(&lane.rig, LANE_TOKEN);
    // The lane root's own instructions, as its last request before the boundary carried them.
    let instructions = instruction_blocks(&requests[start.before - 1]);
    assert_eq!(instructions.len(), 1, "{instructions:?}");
    assert_eq!(instruction_blocks(b), instructions);
    let n = &requests[start.before + 1];
    assert_next_turn_reuses_with(b, n, &instructions);
    assert_paired_read(n, path);
}

/// Whether the saved raw history ends in a successful `finish` batch after `after`.
///
/// This checks the persisted JSON shape locally so the integration test does not depend on the
/// runtime's private `sdk_finished` module.
fn ends_in_own_finish(raw: &[Value], after: usize, expected: &str) -> bool {
    let Some((last_at, last)) = raw.iter().enumerate().next_back() else {
        return false;
    };
    if last["role"] != "assistant"
        || !last["content"].as_array().is_some_and(|content| {
            content.len() == 1
                && content[0]["type"] == "text"
                && content[0]["text"].as_str() == Some(expected)
        })
    {
        return false;
    }
    let Some((batch_at, batch)) = raw[..last_at]
        .iter()
        .enumerate()
        .rev()
        .find(|(_, message)| message["role"] == "assistant")
    else {
        return false;
    };
    if batch_at < after {
        return false;
    }
    let Some(blocks) = batch["content"].as_array() else {
        return false;
    };
    let mut calls = HashMap::new();
    for block in blocks.iter().filter(|block| block["type"] == "tool_use") {
        let (Some(id), Some(name), Some(input)) = (
            block["id"].as_str(),
            block["name"].as_str(),
            block.get("input"),
        ) else {
            return false;
        };
        if calls.insert(id, (name, input)).is_some() {
            return false;
        }
    }
    if calls.is_empty() {
        return false;
    }
    let mut results = HashMap::new();
    for message in &raw[batch_at + 1..last_at] {
        if message["role"] != "user" {
            return false;
        }
        let Some(content) = message["content"].as_array() else {
            return false;
        };
        if content.is_empty() {
            return false;
        }
        for block in content {
            if block["type"] != "tool_result" {
                return false;
            }
            let (Some(id), Some(is_error)) =
                (block["tool_call_id"].as_str(), block["is_error"].as_bool())
            else {
                return false;
            };
            if !calls.contains_key(id) || results.insert(id, is_error).is_some() {
                return false;
            }
        }
    }
    if results.len() != calls.len() {
        return false;
    }
    let mut finished = calls
        .iter()
        .filter(|(id, (name, _))| *name == "finish" && results.get(*id) == Some(&false));
    let Some((_, (_, input))) = finished.next() else {
        return false;
    };
    finished.next().is_none() && input["result"].as_str() == Some(expected)
}

// Given: a finished lane root, and a scripted model that reads in each continued turn and ends
//        the first one with the root's own `finish`
// When: its lead sends a supplement, and after that turn and a cold restart another one, with no
//       input of a person in between
// Then: each starts its own boundary under the full cache gate and with no mark of a possible
//       duplicate; the allowance is used by the first and given back by its `finish`
#[tokio::test(flavor = "multi_thread")]
async fn a_finish_lets_a_lead_input_start_a_second_boundary_with_no_human_input() {
    let script = vec![
        say("lead ready"),
        say("lane ready"),
        call("toolu_l6_a", "finish", json!({"result":"lane done"})),
        call("toolu_l6_b", READ, json!({"path":"a.txt"})),
        call("toolu_l6_c", "finish", json!({"result":"second"})),
        call("toolu_l6_d", READ, json!({"path":"b.txt"})),
        say("read it"),
    ];
    let mock = claude_agent_sdk_support::mock::Mock::scripted(script).await;
    let lane = finish(waiting_lane_on(Rig::start_observing_mcp_on(mock).await).await).await;

    let first = lane.supplement("s1", "SUPPLEMENT-ONE keep going");
    let start = lane.start();
    let hold = lane.rig.executed.hold_at(lane.rig.executed.count() + 1);
    let mut events = lane.rig.bus.subscribe();
    assert_eq!(
        lane.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    hold.reached().await;
    assert!(allowance_used(&lane.rig, lane.root));
    let b = assert_lane_boundary(&lane, &lane.rig.runtime, &start, "SUPPLEMENT-ONE");
    hold.release();
    until_phase(&mut events, lane.root, AgentRunPhase::Done).await;
    lane.rig.runtime.wait(lane.root).await.unwrap();
    sdk::wait_retired().await;
    assert_follow_up(&lane, &start, &b, "a.txt");
    assert!(!allowance_used(&lane.rig, lane.root));

    let record = stored(&lane.rig, lane.root);
    assert_eq!(record.terminal_phase, "Done");
    let raw: Vec<Value> = serde_json::from_str(&record.messages_json).unwrap();
    let checkpoints = stored_checkpoints(&lane.rig, lane.root);
    let after = checkpoints
        .last()
        .expect("the boundary saved its checkpoint")["range"][1]
        .as_u64()
        .expect("checkpoint end is a raw-history position") as usize;
    assert!(ends_in_own_finish(&raw, after, "second"));
    let config: Value = serde_json::from_str(&record.config_json).unwrap();
    assert_ne!(
        config["completed_turn_end"]
            .as_u64()
            .map(|end| end as usize),
        Some(raw.len()),
        "the saved completion must be proved by finish, not a completed text turn"
    );

    let mut error_finish = raw.clone();
    let finish_result = error_finish
        .iter_mut()
        .flat_map(|message| message["content"].as_array_mut().into_iter().flatten())
        .find(|block| block["type"] == "tool_result" && block["tool_call_id"] == "toolu_l6_c")
        .expect("the scripted finish has a saved result");
    finish_result["is_error"] = json!(true);
    assert!(!ends_in_own_finish(&error_finish, after, "second"));

    let mut user_text_after_finish = raw.clone();
    user_text_after_finish.push(json!({
        "role": "user",
        "content": [{"type": "text", "text": "after the finish"}]
    }));
    assert!(!ends_in_own_finish(
        &user_text_after_finish,
        after,
        "second"
    ));

    assert_eq!(lane.receipts(&first), 1);

    let process = next_core(&lane);
    let second = lane.supplement("s2", "SUPPLEMENT-TWO again");
    let start = lane.start();
    let mut events = process.bus.subscribe();
    assert_eq!(
        drive_on(&process, &lane).await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    until_phase(&mut events, lane.root, AgentRunPhase::Waiting).await;
    let b = assert_lane_boundary(&lane, &process.runtime, &start, "SUPPLEMENT-TWO");
    assert_follow_up(&lane, &start, &b, "b.txt");
    assert!(!allowance_used(&lane.rig, lane.root), "the turn completed");
    assert_eq!(lane.receipts(&second), 1);
    assert_eq!(lane.lane_requests(), start.before + 2, "no other request");
    lane.assert_lead_not_asked();
}
