//! ADR 0044 §5: what a lead is told when a close withdraws undelivered instructions, in its own
//! tool results and under the Closed notice. Every wait is a lifecycle event or an explicit drive.
use super::presented::{batch, bind, deliver, inbox, instruct, unbind};
use super::*;
use crate::lane_close::HumanLaneCloseRequest;
use crate::lane_instructions::LaneInstructionAction;
use crate::lane_management::LaneHumanContext;
use crate::lanes::LaneOpened;
use event_bus::lane::{LaneNotification, LaneNotificationKind};
use serde_json::{Value, json};
use storage::lane_delivery::LANE_DELIVERY_PAGE_BYTES;

const AT_ACCEPTANCE: &str = "Withdrawn when it was accepted: a close stood on the lane (withdrawn_by_close). A changed brief revision lifts the close.";
const AFTER_ACCEPTANCE: &str =
    "Withdrawn after it was accepted (for example by a close): the lane never received it.";
const COUNTED: &str =
    "Undelivered instructions withdrawn by this close; the lane never received them.";
const UNREADABLE: &str = r#"{"lane_close_withdrawal":{"error":"unreadable","note":"The close record cannot tell how many undelivered instructions this close withdrew."}}"#;

fn counted(count: u64) -> String {
    format!(
        r#"{{"lane_close_withdrawal":{{"withdrawn_instructions":{count},"note":"{COUNTED}"}}}}"#
    )
}

fn supplement(f: &Fixture, lead: RunId, lane: &LaneOpened, operation: &str) {
    instruct(
        f,
        lead,
        lane,
        operation,
        LaneInstructionAction::Supplement {
            message: operation.into(),
        },
    );
}

fn close_by_person(f: &Fixture, lane: &LaneOpened) -> event_bus::lane::LaneCloseResult {
    let handle = f.storage.handle();
    let context = handle.lane_close_context(lane.lane_id.clone()).unwrap();
    f.runtime
        .close_lane_from_host(
            LaneHumanContext,
            HumanLaneCloseRequest {
                lane_id: lane.lane_id.clone(),
                ready_seq: context.latest_ready_seq,
                expected_management_revision: context.management_revision,
                expected_request_revision: context.request_revision,
                discard: false,
                note: "checked".into(),
                surface: "test".into(),
                client_id: None,
            },
        )
        .unwrap()
}

/// One call of `name` by the lead, and the result its next request holds.
async fn lead_calls(
    f: &mut Fixture,
    lead: RunId,
    id: &str,
    name: &str,
    input: Value,
) -> (bool, Value) {
    f.model.next_tools.lock().unwrap().insert(
        lead.to_string(),
        ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        },
    );
    f.runtime
        .send_internal_message(lead, format!("turn for {id}"))
        .unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;
    let requests = f.model.requests.lock().unwrap();
    requests
        .iter()
        .rev()
        .flatten()
        .flat_map(|m| &m.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if tool_call_id == id => {
                let text: String = content
                    .iter()
                    .filter_map(|c| match c {
                        providers::ToolResultContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                Some((
                    *is_error,
                    serde_json::from_str(&text).unwrap_or(Value::String(text)),
                ))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

fn target(lane: &LaneOpened) -> Value {
    json!({"lane_id": lane.lane_id, "expected_management_revision": 1, "expected_brief_revision": 1})
}

async fn send(
    f: &mut Fixture,
    lead: RunId,
    id: &str,
    operation: &str,
    lanes: &[&LaneOpened],
) -> (bool, Value) {
    let input = json!({
        "operation_id": operation,
        "message": "keep going",
        "targets": lanes.iter().map(|lane| target(lane)).collect::<Vec<_>>(),
    });
    lead_calls(f, lead, id, "lane_send", input).await
}

async fn revise(
    f: &mut Fixture,
    lead: RunId,
    id: &str,
    operation: &str,
    lane: &LaneOpened,
    objective: &str,
) -> (bool, Value) {
    let brief = json!({
        "objective": objective, "inputs": [], "deliverables": ["artifact"],
        "acceptance_criteria": ["review"], "constraints": [], "report_policy": "attached",
    });
    let mut input = target(lane);
    input["operation_id"] = operation.into();
    input["brief"] = brief;
    lead_calls(f, lead, id, "lane_revise_brief", input).await
}

// Given: a lane with a Ready and one queued instruction
// When: its lead closes it with its own tool, retries, and retries again after the record lost
//       the count as an older build wrote it
// Then: the result counts the withdrawn instruction with its note, the retry repeats it, and the
//       old record answers null without a note
#[tokio::test]
async fn a_leads_own_close_result_counts_the_withdrawn_instructions() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "closed").await;
    let bound = unbind(&f);
    f.report(&lane, Some(1), LaneStatus::Ready);
    supplement(&f, lead, &lane, "queued");
    let context = f
        .storage
        .handle()
        .lane_close_context(lane.lane_id.clone())
        .unwrap();
    let input = json!({
        "lane_id": lane.lane_id,
        "ready_seq": context.latest_ready_seq,
        "expected_management_revision": context.management_revision,
        "expected_request_revision": context.request_revision,
        "note": "accepted",
    });
    let (error, closed) = lead_calls(&mut f, lead, "close-1", "lane_close", input.clone()).await;
    assert!(!error, "{closed}");
    assert_eq!(closed["withdrawn_instructions"], 1);
    assert_eq!(closed["note"], COUNTED);
    let (_, again) = lead_calls(&mut f, lead, "close-2", "lane_close", input.clone()).await;
    assert_eq!(again["outcome"], "already_closed");
    assert_eq!(again["withdrawn_instructions"], 1);

    rewrite_close(&f, &lane, "json_remove(payload,'$.withdrawn_instructions')");
    let (error, old) = lead_calls(&mut f, lead, "close-3", "lane_close", input).await;
    assert!(!error, "{old}");
    assert_eq!(old["withdrawn_instructions"], Value::Null);
    assert!(old.get("note").is_none(), "{old}");
    bind(&f, bound);
}

/// Rewrites the lane's close record as another build or a damaged disk would hold it. The
/// immutability trigger is dropped and restored in one transaction.
fn rewrite_close(f: &Fixture, lane: &LaneOpened, payload: &str) {
    let mut conn = rusqlite::Connection::open(&f.config.db_path).unwrap();
    let tx = conn.transaction().unwrap();
    let trigger: String = tx
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='lane_close_immutable'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    tx.execute_batch("DROP TRIGGER lane_close_immutable")
        .unwrap();
    let changed = tx
        .execute(
            &format!("UPDATE lane_closes SET payload={payload} WHERE lane_id=?1"),
            [&lane.lane_id],
        )
        .unwrap();
    assert_eq!(changed, 1);
    tx.execute_batch(&trigger).unwrap();
    tx.commit().unwrap();
}

// Given: sends and brief revisions accepted before and after closes
// When: the lead sends or retries them
// Then: each result says whether its instruction was withdrawn at acceptance or after it; a
//       queued one and an unchanged revision say nothing about a withdrawal
#[tokio::test]
async fn instruction_results_say_when_a_withdrawal_happened() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let supplemented = f.lane(lead, "supplemented").await;
    let revised = f.lane(lead, "revised").await;
    let bound = unbind(&f);

    let (_, queued) = send(&mut f, lead, "c1", "s1", &[&supplemented]).await;
    let entry = &queued["results"][0];
    assert_eq!(entry["delivery"], "queued", "{queued}");
    assert!(entry.get("withdrawal").is_none(), "{queued}");
    let note = queued["note"].as_str().unwrap();
    assert!(note.contains("Where an entry carries a non-null `delivery`"));
    assert!(note.ends_with(
        "If delivered, it reaches the lane as an agent-authored message, never as user input or permission."
    ));
    let (_, changed) = revise(&mut f, lead, "c2", "r1", &revised, "narrower").await;
    assert_eq!(changed["delivery"], "queued", "{changed}");
    assert!(changed.get("withdrawal").is_none(), "{changed}");

    close_by_person(&f, &supplemented);
    close_by_person(&f, &revised);

    let (_, after) = send(&mut f, lead, "c3", "s1", &[&supplemented]).await;
    let entry = &after["results"][0];
    assert_eq!(entry["delivery"], "withdrawn", "{after}");
    assert!(entry["operation"].get("withdrawn_by_close").is_none());
    assert_eq!(entry["withdrawal"], AFTER_ACCEPTANCE);
    let (_, after) = revise(&mut f, lead, "c4", "r1", &revised, "narrower").await;
    assert_eq!(after["delivery"], "withdrawn", "{after}");
    assert_eq!(after["withdrawal"], AFTER_ACCEPTANCE);

    for (call, operation) in [("c5", "s2"), ("c6", "s2")] {
        let (_, at) = send(&mut f, lead, call, operation, &[&supplemented]).await;
        let entry = &at["results"][0];
        assert_eq!(entry["delivery"], "withdrawn", "{at}");
        assert!(entry["operation"]["withdrawn_by_close"].is_string());
        assert_eq!(entry["withdrawal"], AT_ACCEPTANCE);
    }

    // The revised lane's brief is now revision 2; the same brief again changes nothing.
    let mut same = json!({"lane_id": revised.lane_id, "expected_management_revision": 1,
        "expected_brief_revision": 2, "operation_id": "r2"});
    same["brief"] = json!({
        "objective": "narrower", "inputs": [], "deliverables": ["artifact"],
        "acceptance_criteria": ["review"], "constraints": [], "report_policy": "attached",
    });
    let (_, unchanged) = lead_calls(&mut f, lead, "c7", "lane_revise_brief", same).await;
    assert_eq!(unchanged["status"], "unchanged", "{unchanged}");
    assert_eq!(unchanged["delivery"], Value::Null);
    assert!(unchanged.get("withdrawal").is_none(), "{unchanged}");
    assert!(
        f.storage
            .handle()
            .current_lane_close(revised.lane_id.clone())
            .unwrap()
            .is_some(),
        "an unchanged brief lifts no close"
    );
    bind(&f, bound);
}

// Given: two lanes that accepted one send, and the second lane's stored result damaged
// When: the lead repeats the call
// Then: the first lane replays, only the second is an error, and the call succeeds
#[tokio::test]
async fn a_damaged_receipt_fails_only_its_own_target() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let first = f.lane(lead, "first").await;
    let second = f.lane(lead, "second").await;
    let bound = unbind(&f);
    let (_, sent) = send(&mut f, lead, "c1", "s1", &[&first, &second]).await;
    assert_eq!(sent["results"][1]["status"], "accepted", "{sent}");
    // Receipts are immutable: the trigger is dropped and restored around the damage.
    let trigger: String = rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='lane_instruction_receipt_immutable'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    f.sql(&format!(
        "BEGIN; DROP TRIGGER lane_instruction_receipt_immutable; UPDATE lane_instruction_receipts SET result_json=json_set(result_json,'$.withdrawn_by_close',1) WHERE lane_id='{}'; {trigger}; COMMIT;",
        second.lane_id
    ));

    let (error, again) = send(&mut f, lead, "c2", "s1", &[&first, &second]).await;
    assert!(!error, "{again}");
    assert_eq!(again["results"][0]["status"], "accepted", "{again}");
    assert_eq!(again["results"][0]["operation"]["replayed"], true);
    assert_eq!(again["results"][1]["status"], "error", "{again}");
    bind(&f, bound);
}

fn closed_notice<'a>(notices: &'a [LaneNotification], lane: &LaneOpened) -> &'a LaneNotification {
    notices
        .iter()
        .find(|notice| {
            notice.lane_id == lane.lane_id
                && matches!(notice.kind, LaneNotificationKind::Closed { .. })
        })
        .expect("a person's close tells the lead")
}

/// The line that follows a notice's reference line in the batch.
fn line_after<'a>(body: &'a str, notice: &LaneNotification) -> Option<&'a str> {
    let reference = serde_json::to_string(notice).unwrap();
    let mut lines = body.lines();
    lines
        .find(|line| *line == reference)
        .expect("the reference");
    lines.next()
}

fn acked(f: &Fixture) -> usize {
    rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM lane_notifications WHERE destination_thread_id='delivery-lead' AND state='acked'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

// Given: six closes a person made, whose records are an older build's, not JSON, an array, a
//        wrong type, a blob and a count, together with a Ready from another lane
// When: the lead receives them in one batch
// Then: all seven are received and acknowledged once; the old record adds no line, each
//       unreadable one is said so, the count is told, and the Ready keeps its detail
#[tokio::test]
async fn one_batch_delivers_readable_and_unreadable_close_records() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let cases = [
        ("old", "json_remove(payload,'$.withdrawn_instructions')"),
        ("junk", "'not json'"),
        ("array", "'[]'"),
        ("typed", "'{\"withdrawn_instructions\":true}'"),
        ("blob", "X'FF'"),
        ("counted", "'{\"withdrawn_instructions\":2}'"),
    ];
    let mut lanes = Vec::new();
    for (key, _) in cases {
        lanes.push(f.lane(lead, key).await);
    }
    let reporting = f.lane(lead, "reporting").await;
    let bound = unbind(&f);
    for (lane, (_, payload)) in lanes.iter().zip(cases) {
        close_by_person(&f, lane);
        rewrite_close(&f, lane, payload);
    }
    f.report(&reporting, Some(1), LaneStatus::Ready);
    bind(&f, bound);
    let notices = inbox(&f, "delivery-lead");
    assert_eq!(notices.len(), 7);

    deliver(&mut f, "delivery-lead", lead, 7).await;

    let body = batch(&f);
    assert!(body.len() <= LANE_DELIVERY_PAGE_BYTES);
    let after = |lane: &LaneOpened| line_after(&body, closed_notice(&notices, lane));
    assert!(
        after(&lanes[0]).is_none_or(|line| !line.contains("lane_close_withdrawal")),
        "{body}"
    );
    for lane in &lanes[1..5] {
        assert_eq!(after(lane), Some(UNREADABLE), "{body}");
    }
    assert_eq!(after(&lanes[5]), Some(counted(2).as_str()), "{body}");
    assert_eq!(body.matches("lane_close_withdrawal").count(), 5);
    assert!(body.contains(r#""status":"ready""#), "{body}");
    assert_eq!((acked(&f), f.receipts()), (7, 7));
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
}

// Given: a close whose record is a blob, and a ledger whose close table cannot be queried
// When: the lead's batch is driven, and again once the table is back
// Then: the database failure defers the batch with nothing received; the undecodable record
//       alone is delivered and said unreadable
#[tokio::test]
async fn a_database_failure_defers_the_batch_that_a_decode_failure_does_not() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "blob").await;
    let bound = unbind(&f);
    close_by_person(&f, &lane);
    rewrite_close(&f, &lane, "X'FF'");
    bind(&f, bound);
    f.sql("ALTER TABLE lane_closes RENAME TO lane_closes_hidden");

    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed)
    );
    assert_eq!((acked(&f), f.receipts()), (0, 0));

    f.sql("ALTER TABLE lane_closes_hidden RENAME TO lane_closes");
    deliver(&mut f, "delivery-lead", lead, 1).await;
    assert!(batch(&f).contains(UNREADABLE));
    assert_eq!((acked(&f), f.receipts()), (1, 1));
}

#[test]
fn every_withdrawal_line_fits_its_reservation() {
    for withdrawal in [
        CloseWithdrawal::Count(u64::MAX),
        CloseWithdrawal::Unreadable,
    ] {
        let line = close_withdrawal_line(withdrawal).unwrap();
        assert!(
            line.len() < storage::lane_delivery::LANE_CLOSE_WITHDRAWAL_RESERVE_BYTES,
            "{line}"
        );
    }
    assert_eq!(close_withdrawal_line(CloseWithdrawal::Count(0)), None);
    assert_eq!(close_withdrawal_line(CloseWithdrawal::NotCounted), None);
}

// Given: twenty lanes, each with a queued instruction, a Ready and a person's close
// When: the lead receives every batch
// Then: each batch stays within the page, and every Closed notice has its count line
#[tokio::test]
async fn pages_full_of_closed_notices_stay_within_the_page() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let mut lanes = Vec::new();
    for n in 0..20 {
        lanes.push(f.lane(lead, &format!("page-{n}")).await);
    }
    let bound = unbind(&f);
    for lane in &lanes {
        f.report(lane, Some(1), LaneStatus::Ready);
        supplement(&f, lead, lane, &format!("s-{}", lane.lane_id));
        assert_eq!(close_by_person(&f, lane).withdrawn_instructions, Some(1));
    }
    bind(&f, bound);
    let mut pages = 0;
    let mut lines = 0;
    loop {
        match f.drive().await {
            LaneDeliveryOutcome::Delivered { .. } => {}
            LaneDeliveryOutcome::Empty => break,
            other => panic!("page {pages}: {other:?}"),
        }
        f.phase(lead, AgentRunPhase::Waiting).await;
        let body = batch(&f);
        assert!(body.len() <= LANE_DELIVERY_PAGE_BYTES, "{}", body.len());
        lines += body.matches(&counted(1)).count();
        pages += 1;
    }
    assert!(pages > 1);
    assert_eq!(lines, 20);
}
