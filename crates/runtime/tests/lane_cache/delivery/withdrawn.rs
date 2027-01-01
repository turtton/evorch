//! A close withdraws the lane's queued instructions: the lead is told how many, the lane never
//! receives them, and both conversations only grow.
use super::*;
use event_bus::lane::{LaneNotification, LaneNotificationKind, WithdrawalCause};
use runtime::lane_management::{
    LaneHumanContext, LaneManagementAction, LaneManagementContext, LaneManagementRequest,
    ManagedLanePolicy,
};
use storage::lane_instructions::LaneInstructionDelivery;

const WITHDRAWN_TEXT: &str = "WITHDRAWN-SUPPLEMENT keep the old approach";
const COUNT_LINE: &str = r#"{"lane_close_withdrawal":{"withdrawn_instructions":1,"#;

/// Resolves the lead's thread and the first lane's, so both can be delivered to.
struct BothSides {
    targets: Vec<(String, LaneDeliveryTarget)>,
    lead_denied: AtomicBool,
}
impl LaneDeliveryHost for BothSides {
    fn resolve(
        &self,
        thread: &str,
    ) -> Result<LaneDeliveryTarget, storage::lane_delivery::LaneDeliveryNack> {
        if self.lead_denied.load(Ordering::SeqCst) && thread == "cache-delivery-lead" {
            return Err(storage::lane_delivery::LaneDeliveryNack::BindingConflict);
        }
        self.targets
            .iter()
            .find(|(known, _)| known == thread)
            .map(|(_, target)| target.clone())
            .ok_or(storage::lane_delivery::LaneDeliveryNack::UnknownThread)
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), storage::lane_delivery::LaneDeliveryNack> {
        runtime
            .wake_chat(target.root_run_id, target.authority.clone())
            .map(|_| ())
            .map_err(|_| storage::lane_delivery::LaneDeliveryNack::RestoreFailed)
    }
    fn now_ns(&self) -> i64 {
        100
    }
}

/// The delivery fixture with its first lane stopped, so that an instruction stays queued.
struct StoppedLane {
    f: Fixture,
    lane_id: String,
    lane_thread: String,
    lane: RunId,
    host: Arc<BothSides>,
}
impl StoppedLane {
    async fn new() -> Self {
        let stopped = Self::stop_first_lane(Fixture::new().await).await;
        stopped
            .f
            .h
            .runtime
            .bind_lane_delivery_host(stopped.host.clone());
        stopped
    }

    /// [`Self::new`] over [`Fixture::new_manual_unbound`]: no host is bound yet, neither
    /// `f.host` nor the one of both threads in `host`.
    async fn new_manual_unbound() -> Self {
        Self::stop_first_lane(Fixture::new_manual_unbound().await).await
    }

    async fn stop_first_lane(mut f: Fixture) -> Self {
        let lane_id = f.lanes[0].clone();
        let record = f.store.handle().lane(&lane_id).unwrap().unwrap();
        let lane: RunId = record.root_run_id.as_deref().unwrap().parse().unwrap();
        f.store
            .handle()
            .bind_lane_delivery_destination(
                record.thread_id.clone(),
                0,
                storage::lane_delivery::LaneDeliveryOwner {
                    root_run_id: lane.to_string(),
                    generation: record.generation,
                },
                storage::lane_delivery::LaneDestinationAction::Bind,
            )
            .unwrap();
        f.h.runtime
            .stop(lane, runtime::StopScope::SelfOnly)
            .unwrap();
        f.events
            .extend(through_phase(&mut f.h.receiver, lane, AgentRunPhase::Stopped).await);
        f.h.runtime.wait(lane).await.unwrap();
        let host = Arc::new(BothSides {
            targets: vec![
                ("cache-delivery-lead".into(), f.host.target.clone()),
                (
                    record.thread_id.clone(),
                    LaneDeliveryTarget {
                        root_run_id: lane,
                        generation: record.generation,
                        authority: chat_authority(),
                    },
                ),
            ],
            lead_denied: AtomicBool::new(false),
        });
        Self {
            f,
            lane_id,
            lane_thread: record.thread_id,
            lane,
            host,
        }
    }

    fn supplement(&self, call_id: &str, operation: &str) -> ScriptedResponse {
        call(
            call_id,
            "lane_send",
            json!({"operation_id":operation,"message":WITHDRAWN_TEXT,"targets":[{
                "lane_id":self.lane_id,"expected_management_revision":1,
                "expected_brief_revision":1}]}),
        )
    }

    async fn lead_says(&mut self, text: &str, scripts: Vec<ScriptedResponse>) {
        input(
            &mut self.f.h,
            self.f.lead,
            text,
            scripts,
            &mut self.f.events,
        )
        .await;
    }

    fn close_by_person(&self) -> event_bus::lane::LaneCloseResult {
        let context = self
            .f
            .store
            .handle()
            .lane_close_context(self.lane_id.clone())
            .unwrap();
        self.f
            .h
            .runtime
            .close_lane_from_host(
                runtime::lane_management::LaneHumanContext,
                runtime::lane_close::HumanLaneCloseRequest {
                    lane_id: self.lane_id.clone(),
                    ready_seq: context.latest_ready_seq,
                    expected_management_revision: context.management_revision,
                    expected_request_revision: context.request_revision,
                    discard: false,
                    note: "enough".into(),
                    surface: "web".into(),
                    client_id: None,
                },
            )
            .unwrap()
    }

    /// The stopped lane root's own requests.
    fn lane_requests(&self) -> Vec<Value> {
        self.f
            .h
            .mock
            .recorded_requests()
            .iter()
            .filter(|r| r.path == self.f.wire.path())
            .map(|r| crate::support::flat_tools_body(r.body.clone()))
            .filter(|body| {
                body.to_string().contains("delivery first lane")
                    && body["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|t| t["function"]["name"] == "lane_report")
            })
            .collect()
    }

    /// The person resumes the lane and sends it a message: its requests only grow and never
    /// hold the withdrawn text.
    async fn resumed_lane_receives_nothing(&mut self) {
        // A message to the lane raises an intervention notice for the lead. It is left
        // undelivered so that it starts no lead turn of its own.
        self.host.lead_denied.store(true, Ordering::SeqCst);
        let before = self.lane_requests();
        self.f
            .h
            .runtime
            .resume_chat(self.lane, chat_authority())
            .unwrap();
        self.f
            .events
            .extend(through_phase(&mut self.f.h.receiver, self.lane, AgentRunPhase::Waiting).await);
        input(
            &mut self.f.h,
            self.lane,
            "carry on after the resume",
            vec![text_response("lane carries on")],
            &mut self.f.events,
        )
        .await;
        assert_eq!(
            self.f
                .h
                .runtime
                .drive_lane_deliveries(&self.lane_thread)
                .await
                .unwrap(),
            LaneDeliveryOutcome::Empty
        );
        let requests = self.lane_requests();
        assert_eq!(requests.len(), before.len() + 1);
        for pair in requests.windows(2) {
            assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
        }
        assert!(
            requests
                .iter()
                .all(|r| !r.to_string().contains("WITHDRAWN-SUPPLEMENT"))
        );
        assert_eq!(self.delivery(1), LaneInstructionDelivery::Withdrawn);
    }

    fn delivery(&self, seq: u64) -> LaneInstructionDelivery {
        self.f
            .store
            .handle()
            .lane_instruction_delivery(&self.lane_id, seq)
            .unwrap()
            .unwrap()
    }

    /// A supplement is queued on the stopped lane, then a person closes it and the lead reads
    /// the count under the Closed notice.
    async fn closed_by_person(&mut self) {
        let send = self.supplement("w-send", "w1");
        self.lead_says("send a supplement", vec![send, text_response("queued")])
            .await;
        let sent = result(&self.f.h, "w-send");
        assert_eq!(sent["results"][0]["delivery"], "queued", "{sent}");
        self.f
            .h
            .mock
            .enqueue(vec![text_response("the lead saw the close")]);
        assert_eq!(self.close_by_person().withdrawn_instructions, Some(1));
        self.f.delivered_request().await;
        let requests = self.f.requests();
        let notices = requests.last().unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"].as_str())
            .map(|text| text.matches(COUNT_LINE).count())
            .sum::<usize>();
        assert_eq!(notices, 1, "{}", requests.last().unwrap());
    }

    async fn end(mut self) {
        self.f.followup("ordinary turn after the close").await;
        self.f.verify(0);
    }
}

// Given: a stopped lane with a queued supplement
// When: a person closes it and later resumes it
// Then: the lead is told one instruction was withdrawn, and the lane never receives it
#[tokio::test]
async fn a_persons_close_withdraws_a_queued_supplement_and_tells_the_lead() {
    let mut s = StoppedLane::new().await;
    s.closed_by_person().await;
    s.resumed_lane_receives_nothing().await;
    s.end().await;
}

// Given: a stopped lane with a Ready and a queued supplement
// When: its lead closes it, sends another supplement and retries the first
// Then: the close counts one, the new one is withdrawn at acceptance, the retried one after it,
//       and the lane receives none
#[tokio::test]
async fn a_leads_close_and_later_sends_are_answered_as_withdrawn() {
    let mut s = StoppedLane::new().await;
    let first = s.supplement("w-first", "w1");
    s.lead_says("send a supplement", vec![first, text_response("queued")])
        .await;
    // The lead reads neither the Ready nor anything else until its own calls are done.
    s.host.lead_denied.store(true, Ordering::SeqCst);
    s.f.report(0, event_bus::LaneStatus::Ready, 1);
    let context =
        s.f.store
            .handle()
            .lane_close_context(s.lane_id.clone())
            .unwrap();
    let close = call(
        "w-close",
        "lane_close",
        json!({"lane_id":s.lane_id,"ready_seq":context.latest_ready_seq,
            "expected_management_revision":context.management_revision,
            "expected_request_revision":context.request_revision,"note":"done"}),
    );
    let late = s.supplement("w-late", "w2");
    let retry = s.supplement("w-retry", "w1");
    s.lead_says(
        "close and send again",
        vec![close, late, retry, text_response("closed")],
    )
    .await;
    let closed = result(&s.f.h, "w-close");
    assert_eq!(closed["withdrawn_instructions"], 1, "{closed}");
    let entry = result(&s.f.h, "w-late")["results"][0].clone();
    assert_eq!(entry["delivery"], "withdrawn", "{entry}");
    assert!(entry["operation"]["withdrawn_by_close"].is_string());
    assert!(
        entry["withdrawal"]
            .as_str()
            .unwrap()
            .starts_with("Withdrawn when it was accepted"),
        "{entry}"
    );
    let entry = result(&s.f.h, "w-retry")["results"][0].clone();
    assert_eq!(entry["operation"]["replayed"], true, "{entry}");
    assert!(
        entry["withdrawal"]
            .as_str()
            .unwrap()
            .starts_with("Withdrawn after it was accepted"),
        "{entry}"
    );
    assert_eq!(s.delivery(2), LaneInstructionDelivery::Withdrawn);
    s.resumed_lane_receives_nothing().await;
    s.end().await;
}

// Given: a person's close that withdrew a queued supplement
// When: the core restarts and the person resumes the lane
// Then: the restored lane still receives nothing of it
#[tokio::test]
async fn a_withdrawn_supplement_stays_withdrawn_after_a_cold_restart() {
    let mut s = StoppedLane::new().await;
    s.closed_by_person().await;
    s.f.followup("ordinary turn after the close").await;
    s.f.verify(0);
    for run in s.f.h.runtime.list_agents() {
        if run.run_id != s.lane {
            s.f.h
                .runtime
                .stop(run.run_id, runtime::StopScope::SelfOnly)
                .unwrap();
        }
        s.f.h.runtime.wait(run.run_id).await.unwrap();
    }
    restart_runtime(&mut s.f.h, &s.f.config, &s.f.store);
    s.f.h.runtime.bind_lane_delivery_host(s.host.clone());
    assert!(s.f.h.runtime.inspect_agent(s.lane).is_err());
    s.resumed_lane_receives_nothing().await;
}

/// The withdrawal notices in the latest request of the lead, each as its reference line.
fn withdrawal_lines(requests: &[Value]) -> Vec<LaneNotification> {
    requests.last().unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_str())
        .flat_map(str::lines)
        .filter_map(|line| serde_json::from_str::<LaneNotification>(line).ok())
        .filter(|notice| {
            matches!(
                notice.kind,
                LaneNotificationKind::InstructionsWithdrawn { .. }
            )
        })
        .collect()
}

// Given: a stopped lane with a queued supplement, and its lead running
// When: a person changes the lane's policy
// Then: the lead's next request holds one line telling of one withdrawal, the lane never
//       receives the supplement, and both conversations only grow
#[tokio::test]
async fn a_persons_policy_change_withdraws_a_queued_supplement_and_tells_the_lead() {
    let mut s = StoppedLane::new().await;
    let send = s.supplement("w-send", "w1");
    s.lead_says("send a supplement", vec![send, text_response("queued")])
        .await;
    assert_eq!(result(&s.f.h, "w-send")["results"][0]["delivery"], "queued");
    s.f.h
        .mock
        .enqueue(vec![text_response("the lead saw the withdrawal")]);
    let outcome =
        s.f.h
            .runtime
            .set_lane_policy(
                LaneManagementContext::User(LaneHumanContext),
                LaneManagementRequest {
                    operation_id: "w-policy".into(),
                    lane_id: s.lane_id.clone(),
                    expected_management_revision: 1,
                    action: LaneManagementAction::SetPolicy {
                        policy: ManagedLanePolicy::Summary,
                    },
                },
            )
            .unwrap();
    assert_eq!(outcome.operation.withdrawn_instructions, Some(1));
    s.f.delivered_request().await;
    let requests = s.f.requests();
    let told = withdrawal_lines(&requests);
    assert_eq!(told.len(), 1, "{}", requests.last().unwrap());
    assert_eq!(
        told[0].kind,
        LaneNotificationKind::InstructionsWithdrawn {
            withdrawn_instructions: 1,
            cause: WithdrawalCause::ManagementChange,
            change_revision: 2,
        }
    );
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    s.resumed_lane_receives_nothing().await;
    s.end().await;
}

// Given: a supplement an earlier build left queued across a management change, collected by the
//        update, and its lead finished before any delivery host was bound
// When: the host is first bound, the lead is resumed and driven, and later the lane is resumed
// Then: the bind queues the notice without restoring the lead, the resumed lead receives it
//       once, the lane receives nothing, and both roots reuse their prefix
#[tokio::test]
async fn a_collected_leftover_reaches_a_resumed_lead_once_and_keeps_the_prefix() {
    let mut s = StoppedLane::new_manual_unbound().await;
    let send = s.supplement("w-send", "w1");
    s.lead_says("send a supplement", vec![send, text_response("queued")])
        .await;
    assert_eq!(result(&s.f.h, "w-send")["results"][0]["delivery"], "queued");
    let handle = s.f.store.handle();
    let lane = &s.lane_id;
    handle
        .execute_batch_for_test(&format!(
            "UPDATE lanes SET management_revision=management_revision+1 WHERE lane_id='{lane}';
             UPDATE lane_notifications SET state='pending',
               management_revision=(SELECT management_revision FROM lanes WHERE lane_id='{lane}'),
               payload=json_set(payload,'$.management_revision',(SELECT management_revision FROM lanes WHERE lane_id='{lane}'))
             WHERE notification_id IN (SELECT notification_id FROM lane_instructions WHERE lane_id='{lane}');"
        ))
        .unwrap();
    handle
        .execute_batch_for_test(storage::WITHDRAWAL_COLLECT_SQL)
        .unwrap();
    let record = |column: &str| -> String {
        handle
            .query_row_for_test(&format!(
                "SELECT group_concat({column}) FROM lane_instruction_withdrawals WHERE lane_id='{lane}'"
            ))
            .unwrap()
    };
    assert_eq!(record("notice"), "not_yet");
    s.f.finish().await;

    let lead_requests = s.f.requests().len();
    s.f.h.runtime.bind_lane_delivery_host(s.f.host.clone());
    assert_eq!(record("notice"), "sent");
    let queued: u64 = handle
        .query_row_for_test(
            "SELECT count(*) FROM lane_notifications WHERE event_kind='instructions_withdrawn' AND state='pending'",
        )
        .unwrap();
    assert_eq!(queued, 1);
    let drive = |s: &StoppedLane| {
        let runtime = s.f.h.runtime.clone();
        let thread = s.f.host.thread.clone();
        async move { runtime.drive_lane_deliveries(&thread).await.unwrap() }
    };
    assert_eq!(drive(&s).await, LaneDeliveryOutcome::Empty);
    assert_eq!(s.f.host.restores.load(Ordering::SeqCst), 0);
    assert_eq!(s.f.requests().len(), lead_requests);
    assert_eq!(
        s.f.h.runtime.inspect_agent(s.f.lead).unwrap().phase,
        AgentRunPhase::Done
    );

    s.f.h
        .runtime
        .resume_chat(s.f.lead, chat_authority())
        .unwrap();
    s.f.events
        .extend(through_phase(&mut s.f.h.receiver, s.f.lead, AgentRunPhase::Waiting).await);
    s.f.h
        .mock
        .enqueue(vec![text_response("the lead saw the leftover")]);
    // `Busy` would mean that an automatic drive was left behind.
    assert_eq!(
        drive(&s).await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    s.f.delivered_request().await;
    let receipts: u64 = handle
        .query_row_for_test(
            "SELECT count(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')='lane_notification'",
        )
        .unwrap();
    assert_eq!(receipts, 1);
    s.f.followup("ordinary turn after the leftover").await;
    s.f.followup("another ordinary turn").await;
    let requests = s.f.requests();
    let told = withdrawal_lines(&requests);
    assert_eq!(told.len(), 1, "{}", requests.last().unwrap());
    assert_eq!(
        told[0].kind,
        LaneNotificationKind::InstructionsWithdrawn {
            withdrawn_instructions: 1,
            cause: WithdrawalCause::UpdateEarlierManagement,
            change_revision: 2,
        }
    );

    s.f.h.runtime.bind_lane_delivery_host(s.host.clone());
    s.resumed_lane_receives_nothing().await;
    input(
        &mut s.f.h,
        s.lane,
        "one more ordinary turn",
        vec![text_response("lane still carries on")],
        &mut s.f.events,
    )
    .await;
    assert!(s.lane_requests().len() >= 3);
    assert!(s.f.requests().len() >= 3);
    let (lead, lane_run) = (s.f.lead, s.lane);
    s.f.verify_root(lead, "lane_open", None);
    s.f.verify_root(lane_run, "lane_report", Some("delivery first lane"));
}
