//! A lead's supplements and brief revisions reach the lane through the real outbox:
//! whole, in order, once, and without disturbing the lane's provider-visible prefix.
use super::nudge::NudgeFixture;
use super::recovery::FailingHost;
use super::*;
use storage::lane_instructions::LaneInstructionDelivery;

fn lead_run(n: &NudgeFixture) -> RunId {
    n.f.store
        .handle()
        .lane(&n.observation.lane_id)
        .unwrap()
        .unwrap()
        .origin_run_id
        .parse()
        .unwrap()
}
fn send(id: &str, lane_id: &str, management: u64, brief: u64, message: &str) -> ScriptedResponse {
    call(
        id,
        "lane_send",
        json!({"operation_id":id,"message":message,"targets":[{"lane_id":lane_id,
            "expected_management_revision":management,"expected_brief_revision":brief}]}),
    )
}
fn revise(
    id: &str,
    lane_id: &str,
    management: u64,
    brief: u64,
    objective: &str,
) -> ScriptedResponse {
    call(
        id,
        "lane_revise_brief",
        json!({"operation_id":id,"lane_id":lane_id,"expected_management_revision":management,
            "expected_brief_revision":brief,"brief":super::super::brief(objective)}),
    )
}
async fn lead_says(n: &mut NudgeFixture, lead: RunId, scripts: Vec<ScriptedResponse>) {
    input(
        &mut n.f.h,
        lead,
        "instruct the lane",
        scripts,
        &mut n.f.events,
    )
    .await;
}
fn lane_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap_or("").to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn cold_legacy_checkpoint_delivery_and_followup_preserve_the_wire_cache_and_tool_results() {
    // Responses emits the run affinity key on the wire, so equality here is
    // non-vacuous as well as covered by the independent settings assertion.
    let mut n = NudgeFixture::new_with_wire(Wire::Responses).await;
    let root = n.f.lead;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    input(
        &mut n.f.h,
        root,
        "retain this tool result across the restart",
        vec![read_response(2), text_response("retained result")],
        &mut n.f.events,
    )
    .await;
    let before_requests = n.f.requests();
    let before = before_requests.last().unwrap().clone();
    assert_eq!(before["prompt_cache_key"], root.to_string());
    let tool_results: Vec<_> = before["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["type"] == "function_call_output")
        .cloned()
        .collect();
    assert!(!tool_results.is_empty());
    n.f.host.denied.store(true, Ordering::SeqCst);
    lead_says(
        &mut n,
        lead,
        vec![
            send("cold-send", &lane_id, 1, 1, "inspect before retrying"),
            text_response("queued for the lane"),
        ],
    )
    .await;
    n.f.host.checked.notified().await;
    for run in n.f.h.runtime.list_agents() {
        n.f.h.runtime.cancel(run.run_id).unwrap();
        n.f.h.runtime.wait(run.run_id).await.unwrap();
    }
    let mut record = storage::Database::open(&n.f.config)
        .unwrap()
        .run_context(&root.to_string())
        .unwrap()
        .unwrap();
    let mut descriptor: runtime::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    descriptor.restorable = false;
    descriptor.non_restorable_reason = Some("復元対象外の実行状態: ownership".into());
    descriptor.interrupted_tool_calls = vec![runtime::restore::InterruptedToolCall {
        call_id: "unknown-before-restart".into(),
        tool_name: "read".into(),
        result_observed: false,
        may_have_side_effects: true,
    }];
    record.restorable = false;
    record.terminal_phase = "Checkpoint".into();
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    n.f.store.handle().upsert_run_context(&record).unwrap();
    restart_runtime(&mut n.f.h, &n.f.config, &n.f.store);
    assert!(n.f.h.runtime.inspect_agent(root).is_err());
    if let Some(task) = n.f.h.runtime.bind_lane_delivery_host(n.f.host.clone()) {
        task.abort();
    }
    n.f.host.denied.store(false, Ordering::SeqCst);
    n.f.h
        .mock
        .enqueue(vec![text_response("checkpoint recovered")]);
    assert_eq!(
        n.drive().await.unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    n.f.delivered_request().await;
    n.f.followup("ordinary turn after cold checkpoint delivery")
        .await;
    let requests = n.f.requests();
    assert_eq!(requests.len(), before_requests.len() + 2);
    for request in &requests[requests.len() - 2..] {
        assert_append_only(Wire::Responses.protocol(), &before, request).unwrap();
        assert_eq!(request["prompt_cache_key"], root.to_string());
        for result in &tool_results {
            assert!(request["input"].as_array().unwrap().contains(result));
        }
        let text = request.to_string();
        assert!(text.contains("ToolExecutionOutcomeUnknown"));
        assert!(text.contains("inspect before retrying"));
    }
    assert_eq!(n.f.host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(n.receipts(), 1);
    n.f.verify(0);
    n.cancel().await;
}

// Given: a running lane with a queued supplement and brief revision of its lead
// When: the lead detaches it, and the lane's delivery is driven and followed by two turns
// Then: both are withdrawn and recorded for want of a lead, neither reaches the lane, and its
//       requests only grow
#[tokio::test]
async fn instructions_queued_before_a_detach_are_withdrawn_and_the_wire_prefix_is_kept() {
    let mut n = NudgeFixture::new().await;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    // Deny only the automatic trigger: the explicit driver is the completion barrier.
    n.f.host.denied.store(true, Ordering::SeqCst);
    lead_says(
        &mut n,
        lead,
        vec![
            send("send-1", &lane_id, 1, 1, "prefer the small fix"),
            revise("revise-1", &lane_id, 1, 1, "Reworked objective"),
            call(
                "detach",
                "lane_detach",
                json!({"operation_id":"detach-1","lane_id":lane_id,"expected_management_revision":1}),
            ),
            send("late-1", &lane_id, 2, 2, "from a lead that no longer manages the lane"),
            text_response("instructed"),
        ],
    )
    .await;
    let first = result(&n.f.h, "send-1");
    let first = &first["results"][0];
    assert_eq!(first["status"], "accepted");
    assert_eq!(first["delivery"], "queued");
    assert_eq!(first["operation"]["instruction_seq"], 1);
    assert_eq!(first["operation"]["brief_revision"], 1);
    let second = result(&n.f.h, "revise-1");
    assert_eq!(second["operation"]["instruction_seq"], 2);
    assert_eq!(second["operation"]["brief_revision"], 2);
    let detached = result(&n.f.h, "detach");
    assert_eq!(detached["current_lane"]["policy"], "detached");
    assert_eq!(detached["operation"]["withdrawn_instructions"], 2);
    let late: Value = result(&n.f.h, "late-1");
    assert_eq!(late["results"][0]["error"]["code"], "not_current_lead");
    let recorded: String = n
        .f
        .store
        .handle()
        .query_row_for_test(&format!(
            "SELECT group_concat(withdrawn_instructions||':'||reason) FROM lane_instruction_withdrawals WHERE lane_id='{lane_id}'"
        ))
        .unwrap();
    assert_eq!(recorded, "2:the lane has no lead");

    n.f.host.checked.notified().await;
    n.f.host.denied.store(false, Ordering::SeqCst);
    assert_eq!(n.drive().await.unwrap(), LaneDeliveryOutcome::Empty);
    for seq in [1, 2] {
        assert_eq!(
            n.f.store
                .handle()
                .lane_instruction_delivery(&lane_id, seq)
                .unwrap(),
            Some(LaneInstructionDelivery::Withdrawn)
        );
    }
    assert_eq!(n.receipts(), 0);
    n.f.followup("ordinary turn after the detach").await;
    n.f.followup("another ordinary turn").await;

    let requests = n.f.requests();
    assert!(requests.len() >= 3, "{}", requests.len());
    let text = lane_text(requests.last().unwrap());
    assert!(!text.contains("prefer the small fix"));
    assert!(!text.contains("Reworked objective"));
    assert!(!text.contains("Agent-authored instruction"));
    n.f.verify(0);

    let tool_names = |request: &Value| -> Vec<String> {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(
        requests
            .iter()
            .all(|r| !tool_names(r).contains(&"lane_send".to_owned()))
    );
    let lead_tools: Vec<_> =
        n.f.h
            .mock
            .recorded_requests()
            .iter()
            .filter(|r| r.path == Wire::ChatCompletions.path())
            .map(|r| tool_names(&r.body))
            .filter(|names| names.contains(&"lane_send".to_owned()))
            .collect();
    assert!(lead_tools.len() >= 2);
    assert!(
        lead_tools.windows(2).all(|pair| pair[0] == pair[1]),
        "the lead's tool schema never changes with lane state"
    );
    n.cancel().await;
}

#[tokio::test]
async fn a_finished_lane_is_woken_for_an_instruction_and_receives_it_once() {
    let mut n = NudgeFixture::new().await;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    n.f.finish().await;
    n.f.host.denied.store(true, Ordering::SeqCst);
    lead_says(
        &mut n,
        lead,
        vec![
            send("wake-send", &lane_id, 1, 1, "rerun with the new constraint"),
            text_response("sent"),
        ],
    )
    .await;
    n.f.host.checked.notified().await;
    n.f.host.denied.store(false, Ordering::SeqCst);
    n.f.h.mock.enqueue(vec![call(
        "woken-finish",
        "finish",
        json!({"result":"handled the instruction"}),
    )]);
    assert_eq!(
        n.drive().await.unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    n.f.events
        .extend(through_phase(&mut n.f.h.receiver, n.f.lead, AgentRunPhase::Done).await);
    n.f.h.runtime.wait(n.f.lead).await.unwrap();
    assert_eq!(n.f.host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(n.receipts(), 1);
    assert_eq!(n.drive().await.unwrap(), LaneDeliveryOutcome::Empty);
    assert_eq!(n.f.host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(
        n.f.store
            .handle()
            .lane_instruction_delivery(&lane_id, 1)
            .unwrap(),
        Some(LaneInstructionDelivery::Delivered)
    );
}

#[tokio::test]
async fn a_stopped_lane_keeps_the_instruction_pending_until_an_explicit_resume() {
    let mut n = NudgeFixture::new().await;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    n.stopped().await;
    lead_says(
        &mut n,
        lead,
        vec![
            send("stop-send", &lane_id, 1, 1, "hold until resumed"),
            text_response("sent"),
        ],
    )
    .await;
    assert!(matches!(
        n.drive().await.unwrap(),
        LaneDeliveryOutcome::Stopped
            | LaneDeliveryOutcome::Nacked(storage::lane_delivery::LaneDeliveryNack::Stopped)
    ));
    assert_eq!(n.receipts(), 0);
    assert_eq!(
        n.f.store
            .handle()
            .lane_instruction_delivery(&lane_id, 1)
            .unwrap(),
        Some(LaneInstructionDelivery::Queued)
    );
    n.f.h
        .mock
        .enqueue(vec![text_response("read after the explicit resume")]);
    n.f.h
        .runtime
        .resume_chat(n.f.lead, n.f.host.target.authority.clone())
        .unwrap();
    n.f.delivered_request().await;
    assert_eq!(n.receipts(), 1);
    assert_eq!(n.drive().await.unwrap(), LaneDeliveryOutcome::Empty);
    assert_eq!(n.receipts(), 1);
    n.cancel().await;
}

/// Drives the lane's durable wake guard to `suppressed` with the same signal a woken
/// no-progress batch sends, once per batch, until the storage limit trips.
fn suppress_wake_guard(n: &NudgeFixture) {
    let handle = n.f.store.handle();
    for batch in 0..storage::lane_delivery::LANE_NO_PROGRESS_LIMIT {
        let guard = handle
            .lane_wake_guard(n.observation.lane_id.clone())
            .unwrap();
        handle
            .update_lane_wake_guard(
                n.observation.lane_id.clone(),
                guard.revision,
                storage::lane_delivery::LaneGuardSignal::WakeBatch {
                    batch_id: format!("no-progress-{batch}"),
                },
            )
            .unwrap();
    }
    assert!(
        handle
            .lane_wake_guard(n.observation.lane_id.clone())
            .unwrap()
            .suppressed
    );
}

/// A lane whose wake guard is suppressed (no progress for the storage limit of woken
/// batches) takes no new wake from the outbox, and an accepted instruction is an
/// ordinary outbox entry: it stays queued, sends nothing and restores nothing. The
/// existing explicit Resume is the only release, and the instruction then reaches the
/// lane once, in the prefix-preserving place, for both a live and a finished lane.
#[tokio::test]
async fn an_instruction_held_by_a_suppressed_wake_guard_is_delivered_once_after_the_explicit_resume()
 {
    for done in [false, true] {
        let mut n = NudgeFixture::new().await;
        let lead = lead_run(&n);
        let lane_id = n.observation.lane_id.clone();
        if done {
            n.f.finish().await;
        }
        // A message to the lead is a real user input and would reset the guard, so the
        // guard trips only after the instruction is accepted; the automatic trigger is
        // denied until then and the explicit driver is the barrier.
        n.f.host.denied.store(true, Ordering::SeqCst);
        lead_says(
            &mut n,
            lead,
            vec![
                send("held-send", &lane_id, 1, 1, "hold until the guard is reset"),
                text_response("sent"),
            ],
        )
        .await;
        assert_eq!(
            result(&n.f.h, "held-send")["results"][0]["delivery"],
            "queued"
        );
        n.f.host.checked.notified().await;
        n.f.host.denied.store(false, Ordering::SeqCst);
        suppress_wake_guard(&n);
        let sent = n.f.requests().len();
        for _ in 0..3 {
            assert_eq!(n.drive().await.unwrap(), LaneDeliveryOutcome::Empty);
        }
        assert_eq!(n.receipts(), 0);
        assert_eq!(n.f.requests().len(), sent, "nothing reached the lane");
        assert_eq!(n.f.host.restores.load(Ordering::SeqCst), 0);
        assert_eq!(
            n.f.store
                .handle()
                .lane_instruction_delivery(&lane_id, 1)
                .unwrap(),
            Some(LaneInstructionDelivery::Queued)
        );
        assert_eq!(instruction_state(&n), "pending");
        assert!(
            n.f.store
                .handle()
                .lane_wake_guard(lane_id.clone())
                .unwrap()
                .suppressed
        );

        n.f.h.mock.enqueue(if done {
            vec![call(
                "released-finish",
                "finish",
                json!({"result":"handled the held instruction"}),
            )]
        } else {
            vec![text_response("read the held instruction")]
        });
        n.f.h
            .runtime
            .resume_lane_deliveries(&n.f.host.thread, n.f.lead)
            .unwrap();
        if done {
            n.f.events
                .extend(through_phase(&mut n.f.h.receiver, n.f.lead, AgentRunPhase::Done).await);
            n.f.h.runtime.wait(n.f.lead).await.unwrap();
        } else {
            n.f.delivered_request().await;
        }
        assert!(
            !n.f.store
                .handle()
                .lane_wake_guard(lane_id.clone())
                .unwrap()
                .suppressed
        );
        assert_eq!(n.receipts(), 1);
        assert_eq!(
            n.f.store
                .handle()
                .lane_instruction_delivery(&lane_id, 1)
                .unwrap(),
            Some(LaneInstructionDelivery::Delivered)
        );
        assert_eq!(n.drive().await.unwrap(), LaneDeliveryOutcome::Empty);
        assert_eq!(n.receipts(), 1);
        assert_eq!(n.f.host.restores.load(Ordering::SeqCst), usize::from(done));
        if !done {
            n.f.followup("ordinary turn after the released instruction")
                .await;
        }
        let text = lane_text(n.f.requests().last().unwrap());
        assert_eq!(text.matches("hold until the guard is reset").count(), 1);
        n.f.verify(0);
        if !done {
            n.cancel().await;
        }
    }
}

struct ReleaseOnDrop(mock_openai::ResponseGate);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}
fn ready(summary: &str) -> Value {
    json!({"status":"ready","summary":summary,"artifact_refs":[]})
}
fn report_revisions(n: &NudgeFixture) -> Vec<u64> {
    n.f.store
        .handle()
        .lane_reports(&n.observation.lane_id, 0, 20)
        .unwrap()
        .reports
        .iter()
        .map(|report| report.brief_revision)
        .collect()
}

/// `flush_lane_deliveries` runs only between provider requests (turn start and the idle
/// wait), never while a response's tools execute. So at `lane_report` dispatch the
/// delivery receipts are exactly the instructions the answering model's context holds.
/// The gate keeps the response in flight across the claim; it must stay bound to the
/// revision that model saw, and only the next turn may observe (and report) the new one.
#[tokio::test]
async fn a_ready_from_a_response_started_before_delivery_stays_bound_to_the_revision_the_lane_saw()
{
    let mut n = NudgeFixture::new().await;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    n.f.host.denied.store(true, Ordering::SeqCst);
    lead_says(
        &mut n,
        lead,
        vec![
            revise("rev-1", &lane_id, 1, 1, "Reworked objective"),
            text_response("revised"),
        ],
    )
    .await;
    n.f.host.checked.notified().await;

    let (gate, arrived) = mock_openai::ResponseGate::new();
    let _release = ReleaseOnDrop(gate.clone());
    n.f.h.mock.enqueue(vec![
        call(
            "late-ready",
            "lane_report",
            ready("finished before reading the revision"),
        )
        .with_gate(gate.clone()),
        text_response("reported"),
    ]);
    // Input to the lane schedules a delivery too; the denied host answers it, so the
    // instruction is still unclaimed when the lane's request goes out.
    n.f.h
        .runtime
        .send_message(n.f.lead, "report when finished".into())
        .unwrap();
    n.f.host.checked.notified().await;
    tokio::task::spawn_blocking(move || arrived.recv().unwrap())
        .await
        .unwrap();
    assert_eq!(n.receipts(), 0);
    // The lane's request is on the wire. Claim the instruction now; its flush can only
    // happen after this response's tools have run.
    n.f.host.denied.store(false, Ordering::SeqCst);
    let runtime = n.f.h.runtime.clone();
    let thread = n.f.host.thread.clone();
    let drive = tokio::spawn(async move { runtime.drive_lane_deliveries(&thread).await });
    n.f.host.checked.notified().await;
    gate.release();
    assert_eq!(
        drive.await.unwrap().unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    n.f.events
        .extend(through_phase(&mut n.f.h.receiver, n.f.lead, AgentRunPhase::Waiting).await);
    assert_eq!(report_revisions(&n), [1]);
    assert_eq!(
        n.f.store
            .handle()
            .lane(&lane_id)
            .unwrap()
            .unwrap()
            .brief_revision,
        2
    );

    input(
        &mut n.f.h,
        n.f.lead,
        "report again with the revision in context",
        vec![
            call(
                "fresh-ready",
                "lane_report",
                ready("finished the revised brief"),
            ),
            text_response("reported again"),
        ],
        &mut n.f.events,
    )
    .await;
    assert_eq!(report_revisions(&n), [1, 2]);
    n.cancel().await;
}

async fn lane_reports_ready(n: &mut NudgeFixture, call_id: &str, summary: &str) {
    input(
        &mut n.f.h,
        n.f.lead,
        "report the current state",
        vec![
            call(call_id, "lane_report", ready(summary)),
            text_response("reported"),
        ],
        &mut n.f.events,
    )
    .await;
}
fn current_brief_revision(n: &NudgeFixture) -> u64 {
    n.f.store
        .handle()
        .lane(&n.observation.lane_id)
        .unwrap()
        .unwrap()
        .brief_revision
}
fn instruction_state(n: &NudgeFixture) -> String {
    rusqlite::Connection::open(&n.f.config.db_path)
        .unwrap()
        .query_row(
            "SELECT n.state FROM lane_instructions i JOIN lane_notifications n ON n.notification_id=i.notification_id WHERE i.instruction_seq=1",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

/// A stop while the response is in flight abandons it. The instruction is then delivered
/// by the resumed lane, and the late answer of the abandoned request can no longer be
/// recorded: the lane's only report is the one made with the revision in its context.
#[tokio::test]
async fn an_abandoned_response_cannot_report_after_the_revision_was_delivered() {
    let mut n = NudgeFixture::new().await;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    n.f.host.denied.store(true, Ordering::SeqCst);
    lead_says(
        &mut n,
        lead,
        vec![
            revise("rev-1", &lane_id, 1, 1, "Reworked objective"),
            text_response("revised"),
        ],
    )
    .await;
    n.f.host.checked.notified().await;

    let (gate, arrived) = mock_openai::ResponseGate::new();
    let _release = ReleaseOnDrop(gate.clone());
    n.f.h.mock.enqueue(vec![
        call(
            "abandoned-ready",
            "lane_report",
            ready("finished before reading the revision"),
        )
        .with_gate(gate.clone()),
    ]);
    n.f.h
        .runtime
        .send_message(n.f.lead, "report when finished".into())
        .unwrap();
    n.f.host.checked.notified().await;
    tokio::task::spawn_blocking(move || arrived.recv().unwrap())
        .await
        .unwrap();
    n.stopped().await;
    n.f.host.denied.store(false, Ordering::SeqCst);
    n.f.h
        .mock
        .enqueue(vec![text_response("read the revision after the resume")]);
    n.f.h
        .runtime
        .resume_chat(n.f.lead, n.f.host.target.authority.clone())
        .unwrap();
    n.f.delivered_request().await;
    assert_eq!(n.receipts(), 1);
    // The old response arrives only now, after the revision is in the conversation.
    gate.release();
    n.f.followup("anything late from the abandoned request?")
        .await;
    assert_eq!(report_revisions(&n), Vec::<u64>::new());

    lane_reports_ready(&mut n, "fresh-ready", "finished the revised brief").await;
    assert_eq!(report_revisions(&n), [2]);
    n.cancel().await;
}

/// The receipt commits with the conversation snapshot; the ACK is a later step. A
/// failure between them, and a restart after it, must neither deliver the instruction a
/// second time nor make the lane's next report claim the old revision.
#[tokio::test]
async fn an_instruction_received_but_not_acked_survives_restart_without_reinjection() {
    let mut n = NudgeFixture::new().await;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    n.stopped().await;
    lead_says(
        &mut n,
        lead,
        vec![
            revise("rev-1", &lane_id, 1, 1, "Reworked objective"),
            text_response("revised"),
        ],
    )
    .await;
    assert_eq!(n.receipts(), 0);
    n.f.sql("CREATE TRIGGER fail_instruction_ack BEFORE UPDATE OF state ON lane_notifications WHEN NEW.state='acked' BEGIN SELECT RAISE(ABORT,'injected ACK failure'); END;");
    n.f.h
        .mock
        .enqueue(vec![text_response("read the revision after the resume")]);
    n.f.h
        .runtime
        .resume_chat(n.f.lead, n.f.host.target.authority.clone())
        .unwrap();
    n.f.delivered_request().await;
    n.next_failure(0).await;
    assert_eq!(n.receipts(), 1);
    assert_ne!(instruction_state(&n), "acked");
    assert_eq!(
        n.f.store
            .handle()
            .lane_instruction_delivery(&lane_id, 1)
            .unwrap(),
        Some(LaneInstructionDelivery::Delivered),
        "the receipt, not the lost ACK, proves delivery"
    );

    // Restart the lane: the snapshot holds the instruction, so nothing is delivered again.
    n.stopped().await;
    let failures = n.failures();
    n.f.h
        .runtime
        .resume_chat(n.f.lead, n.f.host.target.authority.clone())
        .unwrap();
    n.f.events
        .extend(through_phase(&mut n.f.h.receiver, n.f.lead, AgentRunPhase::Waiting).await);
    n.next_failure(failures).await;
    assert_eq!(n.receipts(), 1);
    lane_reports_ready(&mut n, "after-restart", "finished the revised brief").await;
    assert_eq!(report_revisions(&n), [2]);
    n.f.sql("DROP TRIGGER fail_instruction_ack");
    assert_eq!(n.drive().await.unwrap(), LaneDeliveryOutcome::Empty);
    assert_eq!(n.receipts(), 1);
    let text = lane_text(n.f.requests().last().unwrap());
    assert_eq!(text.matches("Reworked objective").count(), 1);
    n.cancel().await;
}

/// A compaction after delivery is the one history replacement; the delivered revision
/// stays delivered, is never queued again, and later reports are bound to it.
#[tokio::test]
async fn a_delivered_revision_is_not_redelivered_after_compaction_and_binds_later_reports() {
    let mut n = NudgeFixture::new().await;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    n.f.host.denied.store(true, Ordering::SeqCst);
    lead_says(
        &mut n,
        lead,
        vec![
            revise("rev-1", &lane_id, 1, 1, "Reworked objective"),
            text_response("revised"),
        ],
    )
    .await;
    n.f.host.checked.notified().await;
    n.f.host.denied.store(false, Ordering::SeqCst);
    n.f.h.mock.enqueue(vec![text_response("read the revision")]);
    assert_eq!(
        n.drive().await.unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    n.f.delivered_request().await;
    input(
        &mut n.f.h,
        n.f.lead,
        "large old context",
        vec![read_response(1), text_response("large turn complete")],
        &mut n.f.events,
    )
    .await;
    n.stopped().await;
    n.f.h
        .runtime
        .compact_saved_chat(n.f.lead, n.f.host.target.authority.clone())
        .await
        .unwrap();
    loop {
        let e = n.f.h.receiver.recv().await.unwrap();
        let done = matches!(&e.kind,EventKind::Compaction(CompactionEvent::Compacted{run_id,..})if run_id==&n.f.lead.to_string());
        n.f.events.push(e);
        if done {
            break;
        }
    }
    n.f.h
        .runtime
        .resume_chat(n.f.lead, n.f.host.target.authority.clone())
        .unwrap();
    n.f.events
        .extend(through_phase(&mut n.f.h.receiver, n.f.lead, AgentRunPhase::Waiting).await);
    assert_eq!(n.drive().await.unwrap(), LaneDeliveryOutcome::Empty);
    assert_eq!(n.receipts(), 1);
    assert_eq!(
        n.f.store
            .handle()
            .lane_instruction_delivery(&lane_id, 1)
            .unwrap(),
        Some(LaneInstructionDelivery::Delivered)
    );
    lane_reports_ready(&mut n, "after-compaction", "finished the revised brief").await;
    assert_eq!(report_revisions(&n), [2]);
    n.f.followup("reuse the compacted prefix").await;
    n.f.verify(1);
    n.cancel().await;
}

/// A restore that keeps failing suppresses recovery. Until the explicit Resume the
/// revision stays queued (the lane's own finishing report is the only one, on the
/// revision it knew); the Resume then delivers it once.
#[tokio::test]
async fn an_instruction_held_by_suppressed_recovery_is_delivered_once_after_resume() {
    let mut n = NudgeFixture::new().await;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    n.f.finish().await;
    let host = Arc::new(FailingHost {
        inner: n.f.host.clone(),
        fail: AtomicBool::new(true),
        attempts: AtomicUsize::new(0),
    });
    n.f.h.runtime.bind_lane_delivery_host(host.clone());
    n.f.host.denied.store(true, Ordering::SeqCst);
    lead_says(
        &mut n,
        lead,
        vec![
            revise("rev-1", &lane_id, 1, 1, "Reworked objective"),
            text_response("revised"),
        ],
    )
    .await;
    n.f.host.checked.notified().await;
    n.f.host.denied.store(false, Ordering::SeqCst);
    for _ in 0..6 {
        assert_eq!(
            n.drive().await.unwrap(),
            LaneDeliveryOutcome::Nacked(storage::lane_delivery::LaneDeliveryNack::RestoreFailed)
        );
    }
    assert_eq!(host.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(n.receipts(), 0);
    assert_eq!(
        n.f.store
            .handle()
            .lane_instruction_delivery(&lane_id, 1)
            .unwrap(),
        Some(LaneInstructionDelivery::Queued)
    );
    assert_eq!(current_brief_revision(&n), 2);
    assert_eq!(report_revisions(&n), [1]);
    host.fail.store(false, Ordering::SeqCst);
    n.f.h
        .mock
        .enqueue(vec![text_response("read after the resume")]);
    n.f.h
        .runtime
        .resume_lane_deliveries(&n.f.host.thread, n.f.lead)
        .unwrap();
    n.f.delivered_request().await;
    assert_eq!(n.receipts(), 1);
    assert_eq!(n.drive().await.unwrap(), LaneDeliveryOutcome::Empty);
    assert_eq!(n.receipts(), 1);
    assert_eq!(current_brief_revision(&n), 2);
    lane_reports_ready(&mut n, "after-resume", "finished the revised brief").await;
    assert_eq!(report_revisions(&n), [1, 2]);
    n.cancel().await;
}

/// The fixture's target resolution with the product's own `restore_root` (the trait default),
/// which is where a failed wake's cause is classified. The driver resolves its target again
/// right after it registered a claim, just before queueing that claim for the live root's
/// loop, so a resolution made while the destination holds a lease tells the test the claim
/// exists and is on its way to that loop.
struct ProductRestoreHost {
    host: Arc<Host>,
    db_path: std::path::PathBuf,
    claims_seen: tokio::sync::watch::Sender<usize>,
}
impl LaneDeliveryHost for ProductRestoreHost {
    fn resolve(
        &self,
        thread: &str,
    ) -> Result<LaneDeliveryTarget, storage::lane_delivery::LaneDeliveryNack> {
        let leased: bool = rusqlite::Connection::open(&self.db_path)
            .unwrap()
            .query_row(
                "SELECT lease_token IS NOT NULL FROM lane_delivery_destinations WHERE thread_id=?1",
                [thread],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if leased {
            self.claims_seen.send_modify(|count| *count += 1);
        }
        self.host.resolve(thread)
    }
    fn now_ns(&self) -> i64 {
        self.host.now_ns()
    }
}

fn lead_ended(n: &NudgeFixture, event: &Event) -> bool {
    matches!(&event.kind, EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
        if run_id == &n.f.lead.to_string()
            && matches!(to, AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped))
}

/// Waits for the provider to hold a request, failing with the root's terminal event instead
/// of waiting forever when the root ends first.
async fn request_arrival(n: &mut NudgeFixture, arrived: std::sync::mpsc::Receiver<()>) {
    let mut arrival = tokio::task::spawn_blocking(move || arrived.recv().is_ok());
    loop {
        tokio::select! {
            biased;
            result = &mut arrival => {
                assert!(result.unwrap(), "the provider closed before the Resume's request arrived");
                return;
            }
            event = n.f.h.receiver.recv() => {
                let event = event.unwrap();
                let ended = lead_ended(n, &event);
                n.f.events.push(event);
                assert!(!ended, "the lane root ended before its Resume request arrived: {:?}", n.f.events.last());
            }
        }
    }
}

/// Completes the lane root's next `count` provider requests, then its turn. With
/// `in_flight_only` the root must not go idle between those requests: the later ones are
/// then calls of the same turn, not a wake of an idle root.
async fn through_requests_and_waiting(n: &mut NudgeFixture, count: usize, in_flight_only: bool) {
    for _ in 0..count {
        loop {
            let event = n.f.h.receiver.recv().await.unwrap();
            let done = matches!(&event.kind, EventKind::Provider(ProviderEvent::RequestCompleted { run_id: Some(run), .. }) if run == &n.f.lead.to_string());
            let ended = lead_ended(n, &event);
            let idle = matches!(&event.kind, EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Waiting, .. }) if run_id == &n.f.lead.to_string());
            n.f.events.push(event);
            assert!(
                !ended,
                "the lane root ended before its request completed: {:?}",
                n.f.events.last()
            );
            assert!(
                !(idle && in_flight_only),
                "the lane root went idle between the requests of one turn"
            );
            if done {
                break;
            }
        }
    }
    n.f.events
        .extend(through_phase(&mut n.f.h.receiver, n.f.lead, AgentRunPhase::Waiting).await);
}

/// A lane root stopped on a saved `wait` (what a cold restart leaves behind) is answered
/// once with the chat-Resume NACK without a provider request. The human's chat Resume then
/// continues it, and the queued instruction arrives once, in the append-only prefix.
///
/// The Resume and the queued delivery run concurrently, so the instruction either reaches
/// the Resume's own first request or is taken in right after it, as a second model call of
/// the same turn. This test takes whichever happens, deciding from the wire the provider
/// actually received; the test below forces the second order.
#[tokio::test]
async fn a_saved_wait_lane_is_nacked_once_then_a_chat_resume_delivers_the_instruction_on_the_same_prefix()
 {
    resume_saved_wait_lane(false).await;
}

/// The same Resume with the delivery held back until the Resume's first request is on the
/// wire, so the instruction deterministically arrives while that request is in flight and
/// reaches the lane as a second model call of the turn.
#[tokio::test]
async fn a_chat_resume_delivers_the_saved_wait_instruction_after_the_resume_request_on_the_same_prefix()
 {
    resume_saved_wait_lane(true).await;
}

/// `hold_delivery` pauses the delivery producers until the Resume's first request has
/// arrived at the provider, which then holds its response.
async fn resume_saved_wait_lane(hold_delivery: bool) {
    use providers::{ContentBlock, Message};
    const INSTRUCTION: &str = "continue after the human resume";
    use runtime::quiesce::{DurableWait, DurableWaitMode, WaitContinuation, WaitKind, WaitPayload};
    let mut n = NudgeFixture::new_with_wire(Wire::Responses).await;
    let root = n.f.lead;
    let lead = lead_run(&n);
    let lane_id = n.observation.lane_id.clone();
    input(
        &mut n.f.h,
        root,
        "work before the saved wait",
        vec![text_response("lane ready")],
        &mut n.f.events,
    )
    .await;
    let before_requests = n.f.requests();
    let before = before_requests.last().unwrap().clone();
    assert_eq!(before["prompt_cache_key"], root.to_string());
    n.f.host.denied.store(true, Ordering::SeqCst);
    lead_says(
        &mut n,
        lead,
        vec![
            send("cold-send", &lane_id, 1, 1, INSTRUCTION),
            text_response("queued for the lane"),
        ],
    )
    .await;
    n.f.host.checked.notified().await;
    for run in n.f.h.runtime.list_agents() {
        n.f.h.runtime.cancel(run.run_id).unwrap();
        n.f.h.runtime.wait(run.run_id).await.unwrap();
    }
    // The snapshot a cold restart leaves: a validated ToolsWaiting boundary on one `wait`.
    let mut record = storage::Database::open(&n.f.config)
        .unwrap()
        .run_context(&root.to_string())
        .unwrap()
        .unwrap();
    let mut descriptor: runtime::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    let mut messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    while messages
        .last()
        .is_some_and(|m| m.role != providers::Role::User)
    {
        messages.pop();
    }
    let position = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
        .count();
    let wait_input = json!({});
    messages.push(Message {
        role: providers::Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "saved-wait".into(),
            name: "wait".into(),
            input: wait_input.clone(),
        }],
    });
    descriptor.recovery_waits = vec![DurableWait {
        requester: root,
        targets: vec![],
        mode: DurableWaitMode::Any,
        tool_call_id: "saved-wait".into(),
        completions: vec![],
        questions: vec![],
        answers: vec![],
        continuation: WaitContinuation {
            tool_name: "wait".into(),
            legacy_result: false,
            consume_mailbox: true,
            payload: Some(WaitPayload {
                position,
                input: wait_input,
                kind: WaitKind::Events,
            }),
        },
    }];
    descriptor.recovery_boundary = Some(runtime::checkpoint::CheckpointBoundary::ToolsWaiting);
    descriptor.restorable = true;
    descriptor.non_restorable_reason = None;
    record.restorable = true;
    record.terminal_phase = "Checkpoint".into();
    record.messages_json = serde_json::to_string(&messages).unwrap();
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    n.f.store.handle().upsert_run_context(&record).unwrap();
    let saved = storage::Database::open(&n.f.config)
        .unwrap()
        .run_context(&root.to_string())
        .unwrap()
        .unwrap();
    restart_runtime(&mut n.f.h, &n.f.config, &n.f.store);
    assert!(n.f.h.runtime.inspect_agent(root).is_err());
    let (claims_seen, mut claimed) = tokio::sync::watch::channel(0);
    if let Some(task) =
        n.f.h
            .runtime
            .bind_lane_delivery_host(Arc::new(ProductRestoreHost {
                host: n.f.host.clone(),
                db_path: n.f.config.db_path.clone(),
                claims_seen,
            }))
    {
        task.abort();
    }
    n.f.host.denied.store(false, Ordering::SeqCst);
    let db_path = n.f.config.db_path.clone();
    let db = || rusqlite::Connection::open(&db_path).unwrap();
    let notification: String = db()
        .query_row(
            "SELECT notification_id FROM lane_notifications WHERE destination_thread_id=?1 AND state!='obsolete'",
            [&n.f.host.thread],
            |r| r.get(0),
        )
        .unwrap();
    let requests_before_nack = n.f.h.mock.recorded_requests().len();
    // The automatic wake is refused once, and every rescan only repeats the NACK.
    for _ in 0..3 {
        assert_eq!(
            n.drive().await.unwrap(),
            LaneDeliveryOutcome::Nacked(
                storage::lane_delivery::LaneDeliveryNack::ChatResumeRequired
            )
        );
    }
    let episode =
        n.f.store
            .handle()
            .active_lane_recovery(n.f.host.thread.clone())
            .unwrap()
            .unwrap();
    assert_eq!(episode.attempts, 1);
    assert_eq!(
        episode.last_failure_class.as_deref(),
        Some(storage::lane_delivery::CHAT_RESUME_REQUIRED)
    );
    assert_eq!(n.f.h.mock.recorded_requests().len(), requests_before_nack);
    assert_eq!(n.receipts(), 0);
    let unchanged = storage::Database::open(&n.f.config)
        .unwrap()
        .run_context(&root.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.messages_json, saved.messages_json);
    assert_eq!(unchanged.config_json, saved.config_json);
    // The human's chat Resume ends the wait and continues the same history. The provider
    // holds the response to the Resume's first request, so the turn cannot end before the
    // delivery is settled below.
    let (gate, arrived) = mock_openai::ResponseGate::new();
    let _release = ReleaseOnDrop(gate.clone());
    n.f.h.mock.enqueue(vec![
        text_response("resumed after the saved wait").with_gate(gate.clone()),
    ]);
    let producers = n.f.h.runtime.producer_gate();
    let held = hold_delivery.then(|| producers.pause());
    n.f.h.runtime.resume_chat(root, chat_authority()).unwrap();
    request_arrival(&mut n, arrived).await;
    let resume_request = n.f.requests()[before_requests.len()].clone();
    let in_resume_request = resume_request.to_string().contains(INSTRUCTION);
    // Either the instruction rode on the Resume's request, or it is taken in after that
    // request and answered by a second model call.
    let resumed_requests = if in_resume_request { 1 } else { 2 };
    if !in_resume_request {
        n.f.h
            .mock
            .enqueue(vec![text_response("answered after the late delivery")]);
    }
    let runtime = n.f.h.runtime.clone();
    let thread = n.f.host.thread.clone();
    let mut driver = std::pin::pin!(runtime.drive_lane_deliveries(&thread));
    let mut delivered = None;
    if let Some(pause) = held {
        assert!(
            !in_resume_request,
            "the held delivery cannot be on the wire yet"
        );
        // Only a lease-holding resolution made after this point counts: the NACKed drives
        // above made such resolutions too. The paused producers keep any other delivery out.
        let baseline = *claimed.borrow_and_update();
        assert!(producers.resume(pause));
        // The driver is polled here, not spawned: when it reports the resolution of its new
        // claim it reaches the claim's queueing for the live root's loop without suspending,
        // so the held response is still unanswered when the claim is registered. It must not
        // finish before that, whatever its outcome.
        tokio::select! {
            biased;
            outcome = &mut driver => {
                panic!("the delivery ended before its claim reached the root's loop: {outcome:?}")
            }
            seen = claimed.wait_for(|count| *count > baseline) => {
                seen.expect("the host stopped reporting resolutions");
            }
        }
        gate.release();
        let (outcome, ()) = tokio::join!(
            &mut driver,
            through_requests_and_waiting(&mut n, resumed_requests, true)
        );
        delivered = Some(outcome);
    } else {
        gate.release();
        through_requests_and_waiting(&mut n, resumed_requests, false).await;
    }
    if let Some(outcome) = delivered {
        assert_eq!(
            outcome.unwrap(),
            LaneDeliveryOutcome::Delivered { notifications: 1 }
        );
    }
    // Every delivery task the Resume or this test started has finished, ACK included. This
    // is a wait, not a drive: the receipt and the state below are read as the delivery left
    // them.
    producers.drained().await;
    assert_eq!(n.receipts(), 1);
    // The original notification is the one received, once, and then acknowledged.
    let received: i64 = db()
        .query_row(
            "SELECT count(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.notification_id')=?1",
            [&notification],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(received, 1);
    let state: String = db()
        .query_row(
            "SELECT state FROM lane_notifications WHERE notification_id=?1",
            [&notification],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "acked");
    assert_eq!(n.drive().await.unwrap(), LaneDeliveryOutcome::Empty);
    n.f.followup("ordinary turn after the chat resume").await;
    let requests = n.f.requests();
    assert_eq!(requests.len(), before_requests.len() + resumed_requests + 1);
    // Every request after the resume extends the one sent before the restart: the sent
    // history, instructions, tools, settings and affinity key are unchanged.
    for request in &requests[before_requests.len()..] {
        assert_append_only(Wire::Responses.protocol(), &before, request).unwrap();
        for key in ["instructions", "tools", "model", "prompt_cache_key"] {
            assert_eq!(request[key], before[key], "{key}");
        }
    }
    for pair in requests[before_requests.len()..].windows(2) {
        assert_append_only(Wire::Responses.protocol(), &pair[0], &pair[1]).unwrap();
    }
    // The instruction first appears in the last request of the resumed turn, whichever
    // order the delivery took, and is never repeated.
    let first_with_instruction = requests[before_requests.len()..]
        .iter()
        .position(|request| request.to_string().contains(INSTRUCTION))
        .unwrap();
    assert_eq!(first_with_instruction, resumed_requests - 1);
    let last = requests.last().unwrap().to_string();
    assert_eq!(last.matches(INSTRUCTION).count(), 1);
    assert_eq!(n.f.h.mock.remaining_scripts(), 0);
    n.f.verify(0);
    n.cancel().await;
}
