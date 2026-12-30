//! What `ask_user` stores about the lane reports and reminders that woke the lead, with real
//! report writers, claims and delivery.
use crate::wake::harness::*;
use crate::{RunId, lanes::LaneOpened};
use event_bus::{AgentRunPhase, EventKind, LaneStatus, LifecycleEvent};
use serde_json::{Value, json};
use storage::lane_delivery::LaneDeliveryNack;
use storage::question_refs::{QuestionRefOrigin, QuestionRefTarget};
use storage::reminders::{
    NewReminder, REMINDER_DAY_NS, REMINDER_MIN_DELAY_NS, ReminderCreator, ReminderTime,
};

use super::LaneDeliveryOutcome;

use QuestionRefOrigin::{Lead, LeadAndWake, Wake};

fn delivered(outcome: LaneDeliveryOutcome, notifications: usize) {
    assert_eq!(outcome, LaneDeliveryOutcome::Delivered { notifications });
}

async fn lanes(h: &mut Harness, lead: RunId, count: usize) -> Vec<LaneOpened> {
    let mut lanes = Vec::with_capacity(count);
    for n in 0..count {
        lanes.push(h.lane(lead, &format!("lane-{n}")).await);
    }
    lanes
}

/// One Ready report of every lane, in order.
fn ready(h: &Harness, lanes: &[LaneOpened]) -> Vec<QuestionRefTarget> {
    lanes
        .iter()
        .map(|lane| report_target(lane, h.report(lane, LaneStatus::Ready)))
        .collect()
}

/// `targets` in the order the lead was shown them.
fn presented(turn: &Turn, targets: &[QuestionRefTarget]) -> Vec<QuestionRefTarget> {
    let shown = serde_json::to_string(&turn.messages).unwrap();
    let mut ordered = targets.to_vec();
    ordered.sort_by_key(|target| {
        let QuestionRefTarget::LaneReport { lane_id, .. } = target else {
            panic!("a lane report");
        };
        shown.find(lane_id.as_str()).expect("a shown report")
    });
    ordered
}

fn lane_report_ref(target: &QuestionRefTarget) -> Value {
    let QuestionRefTarget::LaneReport { lane_id, seq } = target else {
        panic!("a lane report");
    };
    json!({"kind": "lane_report", "lane_id": lane_id, "seq": seq})
}

fn with_refs(refs: Vec<Value>) -> Value {
    let mut input = ask_input(&[false]);
    input["refs"] = Value::Array(refs);
    input
}

fn woke_only(targets: &[QuestionRefTarget]) -> Vec<(QuestionRefOrigin, QuestionRefTarget)> {
    targets.iter().map(|t| (Wake, t.clone())).collect()
}

/// Every request and result of a run, with the values that differ between runs replaced.
fn normalized(h: &Harness, values: &[String]) -> String {
    let mut text = serde_json::to_string(
        &h.log
            .lock()
            .unwrap()
            .iter()
            .map(|(run, messages)| (run.to_string(), messages.clone()))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let mut by_length: Vec<(usize, &String)> = values.iter().enumerate().collect();
    by_length.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
    for (index, value) in by_length {
        text = text.replace(value.as_str(), &format!("<{index}>"));
    }
    text
}

/// A lead woken by one Ready report asks; returns what it stored and the transcript.
async fn woken_by_a_report(seam: Option<(bool, usize)>) -> (Stored, QuestionRefTarget, String) {
    let mut h = Harness::with_seam(seam);
    let lead = h.idle_lead().await;
    let lane = h.lane(lead, "one").await;
    let seq = h.report(&lane, LaneStatus::Ready);
    delivered(h.drive().await, 1);
    let turn = h.turn(lead).await;
    let (turn, group) = h.ask(turn).await;
    h.idle(turn).await;
    let stored = h.stored(&group);
    let mut values = vec![
        lead.to_string(),
        lane.root_run_id.to_string(),
        lane.lane_id.clone(),
        lane.thread_id.clone(),
        group.strip_prefix("qgroup-").unwrap().to_owned(),
        h.config.db_path.parent().unwrap().display().to_string(),
    ];
    values.extend(h.column("SELECT notification_id FROM lane_notifications ORDER BY rowid"));
    let transcript = normalized(&h, &values);
    (stored, report_target(&lane, seq), transcript)
}

// E2a, E2i: the report that woke the lead is stored as a wake ref, and nothing the model
// reads differs from a run that records nothing.
#[tokio::test]
async fn a_report_that_woke_the_lead_is_stored_and_changes_nothing_the_model_reads() {
    let (stored, report, transcript) = woken_by_a_report(None).await;
    assert_eq!(stored.refs, woke_only(&[report]));
    assert_eq!(stored.counts(), (0, 1, false, false));
    let (control, _, control_transcript) = woken_by_a_report(Some((false, 0))).await;
    assert_eq!((control.refs, control.summary), (vec![], None));
    assert_eq!(transcript, control_transcript);
}

// E2d: the report the lead names that also woke it is one ref with both origins.
#[tokio::test]
async fn a_named_report_that_woke_the_lead_is_lead_and_wake() {
    let mut h = Harness::new();
    let lead = h.idle_lead().await;
    let lane = h.lane(lead, "one").await;
    let report = report_target(&lane, h.report(&lane, LaneStatus::Ready));
    delivered(h.drive().await, 1);
    let turn = h.turn(lead).await;
    let (turn, group) = h
        .ask_with(turn, with_refs(vec![lane_report_ref(&report)]))
        .await;
    h.idle(turn).await;
    let stored = h.stored(&group);
    assert_eq!(stored.refs, [(LeadAndWake, report)]);
    assert_eq!(stored.counts(), (0, 1, false, false));
}

// E2e: a named ref keeps its position and both origins past the eight listed wake sources.
#[tokio::test]
async fn named_reports_of_a_long_batch_are_marked_and_the_rest_listed_up_to_eight() {
    let mut h = Harness::new();
    let lead = h.idle_lead().await;
    let lanes = lanes(&mut h, lead, 12).await;
    let reports = ready(&h, &lanes);
    delivered(h.drive().await, 12);
    let turn = h.turn(lead).await;
    let reports = presented(&turn, &reports);

    let (turn, eleventh) = h
        .ask_with(turn, with_refs(vec![lane_report_ref(&reports[10])]))
        .await;
    let stored = h.stored(&eleventh);
    let mut expected = vec![(LeadAndWake, reports[10].clone())];
    expected.extend(woke_only(&reports[..8]));
    assert_eq!(stored.refs, expected);
    assert_eq!(stored.counts(), (3, 12, false, false));

    let (turn, later) = h
        .ask_with(
            turn,
            with_refs(reports[4..].iter().map(lane_report_ref).collect()),
        )
        .await;
    h.idle(turn).await;
    let stored = h.stored(&later);
    let mut expected: Vec<_> = reports[4..]
        .iter()
        .map(|t| (LeadAndWake, t.clone()))
        .collect();
    expected.extend(woke_only(&reports[..4]));
    assert_eq!(stored.refs, expected);
    assert_eq!(stored.counts(), (0, 12, false, false));
}

// DP-1: a group with seven refs that woke nothing, one that did and eight wake sources.
#[tokio::test]
async fn a_full_group_of_sixteen_refs_is_stored_in_position_order() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    // Two children that never send a message, and four tasks.
    let mut turn = turn;
    let mut children = Vec::new();
    for n in 0..2 {
        let id = format!("delegate-{n}");
        turn.tool(
            &id,
            "delegate",
            json!({"target": {"role": "worker"}, "prompt": "help"}),
        );
        let child = h.child_turn(lead).await;
        children.push(child.run);
        child.text("done");
        turn = h.turn(lead).await;
        assert!(!result_of(&turn.messages, &id).0);
    }
    let tasks = json!({"expected_revision": 0, "operations": (0..4).map(|n| json!({
        "op": "add", "client_ref": format!("t{n}"), "title": format!("task {n}")
    })).collect::<Vec<_>>()});
    let (turn, plan) = h.ok(turn, "plan_update", tasks).await;
    let task_ids: Vec<String> = plan_ids(&plan);
    assert_eq!(task_ids.len(), 4, "{plan}");
    h.idle(turn).await;
    // A report of the previous period, which a real turn end closes.
    let lanes = lanes(&mut h, lead, 13).await;
    let old = report_target(&lanes[12], h.report(&lanes[12], LaneStatus::Ready));
    delivered(h.drive().await, 1);
    let turn = h.turn(lead).await;
    h.idle(turn).await;
    let reports = ready(&h, &lanes[..12]);
    delivered(h.drive().await, 12);
    let turn = h.turn(lead).await;
    let reports = presented(&turn, &reports);

    let mut refs = vec![lane_report_ref(&reports[10])];
    refs.extend(
        task_ids
            .iter()
            .map(|id| json!({"kind": "plan_task", "task_id": id})),
    );
    refs.extend(
        children
            .iter()
            .map(|run| json!({"kind": "run", "run_id": run.to_string()})),
    );
    refs.push(lane_report_ref(&old));
    let (turn, group) = h.ask_with(turn, with_refs(refs)).await;
    h.idle(turn).await;

    let stored = h.stored(&group);
    let mut expected = vec![(LeadAndWake, reports[10].clone())];
    expected.extend(
        task_ids
            .into_iter()
            .map(|task_id| (Lead, QuestionRefTarget::PlanTask { task_id })),
    );
    expected.extend(children.into_iter().map(|run| (Lead, run_target(run))));
    expected.push((Lead, old));
    expected.extend(woke_only(&reports[..8]));
    assert_eq!(stored.refs, expected);
    assert_eq!(stored.counts(), (3, 12, false, false));
}

/// The IDs of the tasks a `plan_update` result created.
fn plan_ids(plan: &Value) -> Vec<String> {
    let created = &plan["created"];
    let ids: Vec<&Value> = match created {
        Value::Array(items) => items.iter().collect(),
        _ => Vec::new(),
    };
    ids.into_iter()
        .filter_map(|item| item[1].as_str())
        .map(str::to_owned)
        .collect()
}

// E2f: above the cap the record only knows a lower bound and says so.
#[tokio::test]
async fn sources_above_the_cap_leave_a_lower_bound() {
    let mut h = Harness::with_seam(Some((true, 24)));
    let lead = h.idle_lead().await;
    let lanes = lanes(&mut h, lead, 25).await;
    let reports = ready(&h, &lanes[..20]);
    delivered(h.drive().await, 20);
    let turn = h.turn(lead).await;
    let reports = presented(&turn, &reports);
    let (turn, first) = h.ask(turn).await;
    assert_eq!(h.stored(&first).counts(), (12, 20, false, false));
    // A second batch of the same period, taken while the lead is in its turn.
    ready(&h, &lanes[20..]);
    let drive = h.offer().await;
    let (turn, _) = h.ok(turn, "plan_read", json!({"view": "tree"})).await;
    delivered(drive.await.unwrap(), 5);
    let (turn, second) = h.ask(turn).await;
    h.idle(turn).await;
    let stored = h.stored(&second);
    assert_eq!(stored.refs, woke_only(&reports[..8]));
    assert_eq!(stored.counts(), (16, 25, true, false));
}

// E2h: a full batch, a second one, and other sources between them keep first-seen order.
#[tokio::test]
async fn batches_and_other_sources_are_counted_once_each_in_first_seen_order() {
    let mut h = Harness::new();
    let lead = h.idle_lead().await;
    let lanes = lanes(&mut h, lead, 25).await;
    let reports = ready(&h, &lanes[..20]);
    delivered(h.drive().await, 20);
    let turn = h.turn(lead).await;
    let reports = presented(&turn, &reports);
    let (turn, first) = h.ask(turn).await;
    assert_eq!(h.stored(&first).refs, woke_only(&reports[..8]));
    assert_eq!(h.stored(&first).counts(), (12, 20, false, false));
    ready(&h, &lanes[20..]);
    let drive = h.offer().await;
    let (turn, _) = h.ok(turn, "plan_read", json!({"view": "tree"})).await;
    delivered(drive.await.unwrap(), 5);
    let (turn, second) = h.ask(turn).await;
    h.idle(turn).await;
    assert_eq!(h.stored(&second).counts(), (17, 25, false, false));
}

// E2h: only Ready and Failed reports are sources; a Working update of a batch is not.
#[tokio::test]
async fn only_ready_and_failed_reports_are_sources() {
    let mut h = Harness::new();
    let lead = h.idle_lead().await;
    let lanes = lanes(&mut h, lead, 3).await;
    let ready = report_target(&lanes[0], h.report(&lanes[0], LaneStatus::Ready));
    h.report(&lanes[1], LaneStatus::Working);
    let failed = report_target(&lanes[2], h.report(&lanes[2], LaneStatus::Failed));
    delivered(h.drive().await, 3);
    let turn = h.turn(lead).await;
    let shown = presented(&turn, &[ready, failed]);
    let (turn, group) = h.ask(turn).await;
    h.idle(turn).await;
    let stored = h.stored(&group);
    assert_eq!(stored.refs, woke_only(&shown));
    assert_eq!(stored.counts(), (0, 2, false, false));
}

// E2b: a report whose receipt did not commit is not a source until it is delivered.
#[tokio::test]
async fn a_report_is_captured_only_once_its_receipt_commits() {
    let mut h = Harness::new();
    let lead = h.idle_lead().await;
    let lane = h.lane(lead, "one").await;
    let report = report_target(&lane, h.report(&lane, LaneStatus::Ready));
    let notification = h.column("SELECT notification_id FROM lane_notifications")[0].clone();
    h.sql(&format!(
        "CREATE TRIGGER fail_receipt BEFORE INSERT ON host_input_receipts WHEN NEW.prompt_id='lane-notification:{notification}' BEGIN SELECT RAISE(ABORT,'injected receipt failure'); END;"
    ));
    let outcome = h.drive().await;
    assert_eq!(
        outcome,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed)
    );
    let turn = h.prompt(lead, "carry on").await;
    let (turn, without) = h.ask(turn).await;
    assert_eq!(
        (h.stored(&without).refs, h.stored(&without).summary),
        (vec![], None)
    );
    h.idle(turn).await;

    h.sql("DROP TRIGGER fail_receipt");
    delivered(h.drive().await, 1);
    let turn = h.turn(lead).await;
    let (turn, group) = h.ask(turn).await;
    h.idle(turn).await;
    assert_eq!(h.stored(&group).refs, woke_only(&[report]));
    assert_eq!(h.stored(&group).counts(), (0, 1, false, false));
}

// E2b: repairing a lost ACK presents nothing again, so it is not counted twice.
#[tokio::test]
async fn an_ack_repair_does_not_count_a_report_again() {
    let mut h = Harness::new();
    let lead = h.idle_lead().await;
    let lane = h.lane(lead, "one").await;
    let report = report_target(&lane, h.report(&lane, LaneStatus::Ready));
    h.sql("CREATE TRIGGER fail_ack BEFORE UPDATE OF state ON lane_notifications WHEN NEW.state='acked' BEGIN SELECT RAISE(ABORT,'injected ACK failure'); END;");
    let attempt = |h: &Harness| {
        let runtime = h.runtime.clone();
        tokio::spawn(async move { runtime.drive_lane_deliveries(THREAD).await })
    };
    let drive = attempt(&h);
    let turn = h.turn(lead).await;
    let _ = drive.await.unwrap();
    assert_ne!(h.column("SELECT state FROM lane_notifications"), ["acked"]);
    h.sql("DROP TRIGGER fail_ack");
    let repair = attempt(&h);
    let (turn, _) = h.ok(turn, "plan_read", json!({"view": "tree"})).await;
    let (turn, group) = h.ask(turn).await;
    h.idle(turn).await;
    repair.await.unwrap().unwrap();
    assert_eq!(h.column("SELECT state FROM lane_notifications"), ["acked"]);
    assert_eq!(h.stored(&group).refs, woke_only(&[report]));
    assert_eq!(h.stored(&group).counts(), (0, 1, false, false));
}

// E2c: a delivered reminder is a source by its delivery row.
#[tokio::test]
async fn a_delivered_reminder_is_a_source_and_a_recurring_aggregate_is_one() {
    for recurring in [false, true] {
        let mut h = Harness::new();
        let lead = h.idle_lead().await;
        let now = h
            .host
            .as_ref()
            .unwrap()
            .now
            .load(std::sync::atomic::Ordering::SeqCst);
        let due = if recurring {
            let turn = h.prompt(lead, "remind me").await;
            let (turn, _) = h
                .ok(
                    turn,
                    crate::scheduled_reminders::SCHEDULE,
                    json!({"body": "check", "repeat": "Mon-Fri 09:00", "count": 5}),
                )
                .await;
            h.idle(turn).await;
            // Past several occurrences, which one delivery covers.
            now + 10 * REMINDER_DAY_NS
        } else {
            let due = now + REMINDER_MIN_DELAY_NS;
            h.storage
                .handle()
                .create_reminder(
                    NewReminder {
                        project_id: "project".into(),
                        thread_id: THREAD.into(),
                        creator: ReminderCreator::Human,
                        creation_key: "once".into(),
                        time: ReminderTime::Absolute(due),
                        body: "look".into(),
                    },
                    now,
                    h.storage.handle().observe_reminder_archive().unwrap(),
                )
                .unwrap();
            due
        };
        h.host
            .as_ref()
            .unwrap()
            .now
            .store(due, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            h.storage
                .handle()
                .promote_due_reminders_page(due, false)
                .unwrap(),
            1
        );
        delivered(h.drive().await, 1);
        let turn = h.turn(lead).await;
        let (turn, group) = h.ask(turn).await;
        h.idle(turn).await;
        let id = h.column("SELECT id FROM reminders WHERE state='delivered'");
        assert_eq!(id.len(), 1, "recurring: {recurring}");
        let stored = h.stored(&group);
        assert_eq!(
            stored.refs,
            woke_only(&[QuestionRefTarget::Reminder { id: id[0].clone() }])
        );
        assert_eq!(stored.counts(), (0, 1, false, false));
    }
}

// N4: a claim that arrives after the post-tools flush is taken before the run idles, and
// belongs to the same period.
#[tokio::test]
async fn a_report_taken_just_before_the_wait_is_in_the_same_period() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    let lane = h.lane(lead, "one").await;
    let (turn, _) = h.ok(turn, "plan_read", json!({"view": "tree"})).await;
    let report = report_target(&lane, h.report(&lane, LaneStatus::Ready));
    let drive = h.offer().await;
    assert_eq!(
        h.column("SELECT state || ':' || (claim_epoch IS NOT NULL) FROM lane_notifications"),
        ["pending:1"]
    );
    h.events.drain_pending_snapshot();
    turn.text("done");
    let turn = h.turn(lead).await;
    delivered(drive.await.unwrap(), 1);
    assert!(
        h.events
            .drain_pending_snapshot()
            .iter()
            .all(|event| !matches!(
                &event.kind,
                EventKind::Lifecycle(
                    LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Waiting, .. }
                ) if *run_id == lead.to_string()
            )),
        "no wait between the last request and the delivery"
    );
    let (turn, group) = h.ask(turn).await;
    h.idle(turn).await;
    assert_eq!(h.stored(&group).refs, woke_only(&[report]));
}

// E2a, E2h: a blocking wait does not end the period: sources from before the question and
// from the wait are both attached to the next one.
#[tokio::test]
async fn a_blocking_wait_keeps_the_period_open() {
    let mut h = Harness::new();
    let lead = h.idle_lead().await;
    let lanes = lanes(&mut h, lead, 2).await;
    let first = report_target(&lanes[0], h.report(&lanes[0], LaneStatus::Ready));
    delivered(h.drive().await, 1);
    let turn = h.turn(lead).await;
    let (turn, blocking) = h.ask_with(turn, ask_input(&[true])).await;
    h.idle(turn).await;
    let second = report_target(&lanes[1], h.report(&lanes[1], LaneStatus::Ready));
    delivered(h.drive().await, 1);
    let turn = h.turn(lead).await;
    h.idle(turn).await;
    h.answer(&blocking);
    let turn = h.turn(lead).await;
    let (turn, group) = h.ask(turn).await;
    h.idle(turn).await;
    assert_eq!(h.stored(&group).refs, woke_only(&[first, second]));
    assert_eq!(h.stored(&group).counts(), (0, 2, false, false));

    // The turn ended with nothing blocking, so the next period starts empty.
    let turn = h.prompt(lead, "again").await;
    let (turn, empty) = h.ask(turn).await;
    h.idle(turn).await;
    assert_eq!(
        (h.stored(&empty).refs, h.stored(&empty).summary),
        (vec![], None)
    );
}
