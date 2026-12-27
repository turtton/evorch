//! A `wait` after a failed `lane_report` in the same batch, on a real lane root with automatic
//! lane delivery. Every synchronization is on an event, a model request or a stored state.
use super::*;
use event_bus::{LANE_SUMMARY_MAX_BYTES, ToolEvent, WaitingCause};
use providers::Message;
use storage::lane_instructions::LaneInstructionDelivery;

const LANE_ROOT: &str = "[Agent-authored lane brief";
const CHILD: &str = "LR-CHILD";
const LEAD: &str = "C9-LEAD";

fn idle() -> Result<ChatResponse, RuntimeError> {
    Ok(text_response("idle", FinishReason::Stop))
}

/// `calls` in order, then idle replies for whatever wakes the run afterwards.
fn script(
    calls: impl IntoIterator<Item = ChatResponse>,
) -> Vec<Result<ChatResponse, RuntimeError>> {
    calls
        .into_iter()
        .map(Ok)
        .chain(std::iter::repeat_with(idle).take(8))
        .collect()
}

struct Hosts {
    lead: LaneDeliveryTarget,
    lane_thread: String,
    lane: LaneDeliveryTarget,
}
impl LaneDeliveryHost for Hosts {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        if thread == THREAD {
            Ok(self.lead.clone())
        } else if thread == self.lane_thread {
            Ok(self.lane.clone())
        } else {
            Err(LaneDeliveryNack::UnknownThread)
        }
    }
    fn now_ns(&self) -> i64 {
        100
    }
}

struct LaneRoot {
    runtime: AgentRuntime,
    model: Arc<ScriptedModel>,
    storage: storage::Storage,
    bus: Arc<EventBus>,
    lead: RunId,
    lane: crate::lanes::LaneOpened,
    child_gate: Arc<Notify>,
    _dir: tempfile::TempDir,
}

impl LaneRoot {
    /// A lead and a lane it leads, both bound to a delivery host whose worker keeps running.
    /// `first` is what the lane root answers its brief with.
    async fn new(first: Vec<Result<ChatResponse, RuntimeError>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("lane-report-batch.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let model = Arc::new(ScriptedModel::new([]));
        model.add_keyed(LEAD, script([])).await;
        model.add_keyed(LANE_ROOT, first).await;
        let child_gate = Arc::new(Notify::new());
        model.gate_key(CHILD, child_gate.clone()).await;
        model.add_keyed(CHILD, script([])).await;
        let bus = Arc::new(EventBus::new(4096));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus.clone())),
            model.clone(),
        )
        .with_sequential_run_ids()
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let authority = RunConfig {
            interactive: true,
            keep_alive: true,
            conversation: true,
            ..Default::default()
        };
        let lead = runtime
            .delegate_chat(THREAD, Role::Orchestrator, LEAD.into(), authority.clone())
            .unwrap();
        model.wait_for_request(0).await;
        phase_waiting(&bus, &runtime, lead).await;
        let lane = runtime
            .open_lane(
                lead,
                "lane",
                event_bus::LaneBrief {
                    verification_requirements: Default::default(),
                    objective: "independent lane".into(),
                    inputs: vec![],
                    deliverables: vec!["artifact".into()],
                    acceptance_criteria: vec!["review".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: event_bus::LanePolicy::Attached,
                },
            )
            .unwrap();
        // The lane root has started once it asks its model.
        model.wait_for_request(1).await;
        let (root, generation) = runtime
            .lane_thread_binding(&lane.thread_id)
            .unwrap()
            .expect("the lane has started");
        assert_eq!(root, lane.root_run_id);
        storage
            .handle()
            .bind_lane_delivery_destination(
                lane.thread_id.clone(),
                0,
                storage::lane_delivery::LaneDeliveryOwner {
                    root_run_id: root.to_string(),
                    generation,
                },
                storage::lane_delivery::LaneDestinationAction::Bind,
            )
            .unwrap();
        runtime
            .bind_lane_delivery_host(Arc::new(Hosts {
                lead: LaneDeliveryTarget {
                    root_run_id: lead,
                    generation: 1,
                    authority,
                },
                lane_thread: lane.thread_id.clone(),
                lane: LaneDeliveryTarget {
                    root_run_id: root,
                    generation,
                    authority: RunConfig {
                        lane_scope: Some(event_bus::LaneScope::Lane),
                        budget: crate::budget_tracker::BudgetSettings::lane_scope(),
                        conversation: true,
                        interactive: true,
                        keep_alive: true,
                        name: Some(format!(
                            "chat:{}:{}",
                            Role::Orchestrator.name(),
                            lane.thread_id
                        )),
                        ..Default::default()
                    },
                },
            }))
            .unwrap();
        Self {
            runtime,
            model,
            storage,
            bus,
            lead,
            lane,
            child_gate,
            _dir: dir,
        }
    }

    /// The first request at or after `from` that satisfies `found`, and its index.
    async fn next_request(
        &self,
        from: usize,
        found: impl Fn(&[Message]) -> bool,
    ) -> (usize, Vec<Message>) {
        for index in from.. {
            let request = self.model.wait_for_request(index).await;
            if found(&request) {
                return (index, request);
            }
        }
        unreachable!("the range is unbounded")
    }

    /// The lane root's background child, started by the `spawn` call of its first turn and held
    /// until the test releases it.
    async fn spawned_child(&self) -> RunId {
        self.next_request(0, |m| of_lane_root(m) && result_of(m, "spawn").is_some())
            .await;
        phase_waiting(&self.bus, &self.runtime, self.lane.root_run_id).await;
        self.runtime
            .list_agents()
            .into_iter()
            .find(|run| run.parent_run_id == Some(self.lane.root_run_id))
            .expect("the lane root has a child")
            .run_id
    }

    /// Reads `events` until the lane root completes the call `done`, or parks in a `wait` named
    /// `parked`. Parking in `refused` fails the test at once.
    async fn until(
        &self,
        events: &mut event_bus::EventReceiver,
        done: Option<&str>,
        parked: Option<&str>,
        refused: Option<&str>,
    ) {
        let root = self.lane.root_run_id.to_string();
        loop {
            match events.recv().await.unwrap().kind {
                EventKind::Tool(ToolEvent::ToolCompleted {
                    call_id,
                    run_id: Some(run_id),
                    ..
                }) if run_id == root && done == Some(call_id.as_str()) => return,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to,
                    waiting,
                    ..
                }) if run_id == root => {
                    if let Some(WaitingCause::WaitTool {
                        call_id: Some(call_id),
                        ..
                    }) = waiting
                    {
                        assert_ne!(Some(call_id.as_str()), refused, "a refused wait parked");
                        if parked == Some(call_id.as_str()) {
                            return;
                        }
                    }
                    assert!(
                        !matches!(
                            to,
                            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                        ),
                        "the lane root ended: {to:?}"
                    );
                }
                _ => {}
            }
        }
    }

    /// Scripts the lane root's next turn and starts it.
    async fn turn(&self, calls: impl IntoIterator<Item = ChatResponse>) {
        self.model.add_keyed(LANE_ROOT, script(calls)).await;
        self.runtime
            .send_message(self.lane.root_run_id, "continue".into())
            .unwrap();
    }

    async fn lane_root_requests(&self) -> Vec<Vec<Message>> {
        let mut requests = self.model.observed().await;
        requests.retain(|request| of_lane_root(request));
        requests
    }

    async fn finish(self) {
        self.child_gate.notify_one();
        cleanup(&self.runtime).await;
    }
}

fn of_lane_root(messages: &[Message]) -> bool {
    messages
        .iter()
        .find(|message| message.role == providers::Role::User)
        .is_some_and(|message| {
            message.content.iter().any(
                |block| matches!(block, ContentBlock::Text { text } if text.starts_with(LANE_ROOT)),
            )
        })
}

/// `(is_error, text)` of the result of the call `id`, when the request holds one.
fn result_of(messages: &[Message], id: &str) -> Option<(bool, String)> {
    messages
        .iter()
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
                        providers::ToolResultContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect(),
            )),
            _ => None,
        })
}

/// How often `needle` stands in the request, in texts and tool results.
fn occurrences(messages: &[Message], needle: &str) -> usize {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .map(|block| match block {
            ContentBlock::Text { text } => text.matches(needle).count(),
            ContentBlock::ToolResult { content, .. } => content
                .iter()
                .map(|part| match part {
                    providers::ToolResultContent::Text { text } => text.matches(needle).count(),
                    _ => 0,
                })
                .sum(),
            _ => 0,
        })
        .sum()
}

fn spawn_child() -> ChatResponse {
    tool_response(
        "spawn",
        "delegate",
        json!({"target":{"role":"worker"},"prompt":"LR-CHILD hold","background":true}),
    )
}

fn batch<const N: usize>(calls: [(&str, &str, Value); N]) -> ChatResponse {
    let mut response = text_response("", FinishReason::ToolUse);
    response.message.content = calls
        .into_iter()
        .map(|(id, name, input)| ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        })
        .collect();
    response
}

#[tokio::test]
async fn a_wait_after_an_oversized_report_is_refused_and_both_errors_reach_the_next_request() {
    const INSTRUCTION: &str = "lead-supplement-while-the-lane-root-waits";
    let f = LaneRoot::new(script([spawn_child()])).await;
    let child = f.spawned_child().await;
    let oversized = "あ".repeat(LANE_SUMMARY_MAX_BYTES / 3) + "a";
    let mut events = f.bus.subscribe();
    f.turn([
        tool_response("lane-wait", "wait", json!({"run_id": child.to_string()})),
        batch([
            (
                "report-big",
                "lane_report",
                json!({"status":"working","summary":oversized}),
            ),
            ("wait-again", "wait", json!({"run_id": child.to_string()})),
        ]),
        tool_response(
            "report-fixed",
            "lane_report",
            json!({"status":"working","summary":"corrected"}),
        ),
    ])
    .await;
    f.until(&mut events, None, Some("lane-wait"), Some("wait-again"))
        .await;

    f.model
        .add_keyed(
            LEAD,
            script([tool_response(
                "lead-send",
                "lane_send",
                json!({"operation_id":"op","message":INSTRUCTION,"targets":[{
                    "lane_id": f.lane.lane_id,
                    "expected_management_revision": 1,
                    "expected_brief_revision": 1,
                }]}),
            )]),
        )
        .await;
    f.runtime
        .send_message(f.lead, "send the supplement".into())
        .unwrap();
    f.until(&mut events, Some("report-fixed"), None, Some("wait-again"))
        .await;

    let requests = f.lane_root_requests().await;
    let after = requests
        .iter()
        .position(|request| result_of(request, "wait-again").is_some())
        .expect("the refusal reached a request");
    let (before, next) = (&requests[after - 1], &requests[after]);
    let (is_error, text) = result_of(next, "report-big").unwrap();
    assert!(is_error, "{text}");
    for part in [
        "invalid_report",
        "UTF-8 bytes, not characters",
        "call lane_report again",
    ] {
        assert!(text.contains(part), "{text}");
    }
    let (is_error, text) = result_of(next, "wait-again").unwrap();
    assert!(is_error, "{text}");
    assert!(
        text.contains("lane_report call report-big failed earlier in this tool batch"),
        "{text}"
    );
    assert!(!matches!(
        f.runtime.inspect_agent(child).unwrap().phase,
        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
    ));
    assert_eq!(
        f.storage
            .handle()
            .lane_instruction_delivery(&f.lane.lane_id, 1)
            .unwrap(),
        Some(LaneInstructionDelivery::Delivered)
    );
    assert_eq!(occurrences(next, INSTRUCTION), 1);
    assert_eq!(&next[..before.len()], &before[..]);
    let reports = f
        .storage
        .handle()
        .lane_reports(&f.lane.lane_id, 0, 20)
        .unwrap()
        .reports;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].report_seq, 1);
    assert_eq!(reports[0].summary, "corrected");
    f.finish().await;
}

#[tokio::test]
async fn a_wait_after_a_report_at_the_byte_limit_parks() {
    let f = LaneRoot::new(script([spawn_child()])).await;
    let child = f.spawned_child().await;
    let full = "あ".repeat(LANE_SUMMARY_MAX_BYTES / 3);
    assert_eq!(full.len(), LANE_SUMMARY_MAX_BYTES);
    let mut events = f.bus.subscribe();
    f.turn([batch([
        (
            "report-full",
            "lane_report",
            json!({"status":"working","summary":full}),
        ),
        (
            "wait-after-valid",
            "wait",
            json!({"run_id": child.to_string()}),
        ),
    ])])
    .await;
    f.until(&mut events, None, Some("wait-after-valid"), None)
        .await;

    let parked = f.lane_root_requests().await;
    assert!(
        parked
            .iter()
            .all(|request| result_of(request, "report-full").is_none()),
        "no request follows the batch while the wait holds"
    );
    assert_eq!(
        f.storage
            .handle()
            .lane_report(&f.lane.lane_id, 1)
            .unwrap()
            .unwrap()
            .summary,
        full
    );
    f.child_gate.notify_one();
    let (_, next) = f
        .next_request(0, |m| {
            of_lane_root(m) && result_of(m, "wait-after-valid").is_some()
        })
        .await;
    assert!(!result_of(&next, "report-full").unwrap().0);
    let (is_error, text) = result_of(&next, "wait-after-valid").unwrap();
    assert!(!is_error && text.contains(&child.to_string()), "{text}");
    f.finish().await;
}

#[tokio::test]
async fn a_long_japanese_summary_is_stored_delivered_and_listed_in_full() {
    let summary = "あ".repeat(666) + "ab";
    assert_eq!(summary.len(), 2000);
    let f = LaneRoot::new(script([tool_response(
        "report-long",
        "lane_report",
        json!({"status":"ready","summary":summary}),
    )]))
    .await;
    let (_, reported) = f
        .next_request(0, |m| {
            of_lane_root(m) && result_of(m, "report-long").is_some()
        })
        .await;
    assert!(!result_of(&reported, "report-long").unwrap().0);
    assert_eq!(
        f.storage
            .handle()
            .lane_report(&f.lane.lane_id, 1)
            .unwrap()
            .unwrap()
            .summary,
        summary
    );
    let (delivered, _) = f
        .next_request(0, |m| !of_lane_root(m) && occurrences(m, &summary) == 1)
        .await;

    f.model
        .add_keyed(
            LEAD,
            script([tool_response("lead-list", "lane_list", json!({}))]),
        )
        .await;
    f.runtime
        .send_message(f.lead, "list the lanes".into())
        .unwrap();
    let (_, listed) = f
        .next_request(delivered, |m| result_of(m, "lead-list").is_some())
        .await;
    let (is_error, text) = result_of(&listed, "lead-list").unwrap();
    assert!(!is_error, "{text}");
    let list: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(list["items"][0]["latest_report"]["summary"], json!(summary));
    f.finish().await;
}

/// The batch is `first` then `wait(child)`: the wait is refused, naming `first`.
async fn assert_refused(input: Value, expected: &str) {
    let f = LaneRoot::new(script([spawn_child()])).await;
    let child = f.spawned_child().await;
    let mut events = f.bus.subscribe();
    f.turn([
        batch([
            ("report-bad", "lane_report", input),
            ("wait-again", "wait", json!({"run_id": child.to_string()})),
        ]),
        tool_response("after-refusal", "list_agents", json!({})),
    ])
    .await;
    f.until(&mut events, Some("after-refusal"), None, Some("wait-again"))
        .await;
    let (_, next) = f
        .next_request(0, |m| {
            of_lane_root(m) && result_of(m, "wait-again").is_some()
        })
        .await;
    let (is_error, text) = result_of(&next, "report-bad").unwrap();
    assert!(is_error && text.contains(expected), "{text}");
    let (is_error, text) = result_of(&next, "wait-again").unwrap();
    assert!(
        is_error && text.contains("lane_report call report-bad failed earlier in this tool batch"),
        "{text}"
    );
    f.finish().await;
}

#[tokio::test]
async fn a_wait_after_a_malformed_report_is_refused() {
    assert_refused(json!("oops"), "").await;
}

#[tokio::test]
async fn a_wait_after_a_report_over_the_whole_limit_is_refused() {
    // 2,100 quotes fit the summary limit; escaped, the report does not fit 4,096 bytes.
    assert_refused(
        json!({"status":"working","summary":"\"".repeat(2100)}),
        "UTF-8 bytes of the report serialized as JSON",
    )
    .await;
}

#[tokio::test]
async fn a_wait_after_a_failed_call_that_delivers_nothing_parks() {
    let f = LaneRoot::new(script([spawn_child()])).await;
    let child = f.spawned_child().await;
    let mut events = f.bus.subscribe();
    f.turn([batch([
        ("inspect-bad", "inspect_agent", json!({"run_id":"run-999"})),
        (
            "wait-after-inspect",
            "wait",
            json!({"run_id": child.to_string()}),
        ),
    ])])
    .await;
    f.until(&mut events, None, Some("wait-after-inspect"), None)
        .await;
    f.child_gate.notify_one();
    let (_, next) = f
        .next_request(0, |m| {
            of_lane_root(m) && result_of(m, "wait-after-inspect").is_some()
        })
        .await;
    let (is_error, text) = result_of(&next, "inspect-bad").unwrap();
    assert!(is_error, "{text}");
    assert!(!result_of(&next, "wait-after-inspect").unwrap().0);
    f.finish().await;
}
