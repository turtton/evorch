//! Typed artifact references as the real producer writes them and the real consumer shows them:
//! a lane root's `lane_report` call, the durable outbox, the batch the lead reads. Every wait is a
//! lifecycle event or an explicit drive.
use super::unreadable_report::{MISMATCH, damage_report_in_place};
use super::*;
use crate::escalation_review::support::SingleQuestion as _;
use serde_json::{Value, json};
use storage::lane_delivery::LANE_REPORT_DECODE_MARK;

/// The lane notification batch the lead read, the newest request that holds one.
fn notice_body(f: &Fixture) -> String {
    let requests = f.model.requests.lock().unwrap();
    requests
        .iter()
        .rev()
        .flatten()
        .flat_map(|m| &m.content)
        .find_map(|block| match block {
            ContentBlock::Text { text } if text.starts_with(LANE_NOTICE_HEADER) => {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("a request holds the batch")
}

/// The JSON lines of [`notice_body`].
fn notice_lines(f: &Fixture) -> Vec<serde_json::Value> {
    notice_body(f)
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// A `lane_report` call the lane root makes on its next turn: scripted, run by the real tool.
pub(super) async fn root_reports(
    f: &mut Fixture,
    lane: &crate::lanes::LaneOpened,
    id: &str,
    input: Value,
) {
    f.model.next_tools.lock().unwrap().insert(
        lane.root_run_id.to_string(),
        ContentBlock::ToolUse {
            id: id.into(),
            name: "lane_report".into(),
            input,
        },
    );
    f.runtime
        .send_internal_message(lane.root_run_id, format!("turn for {id}"))
        .unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
}

/// Whether the lane root's tool result for `id` is an error, read from its next request.
fn result_is_error(f: &Fixture, id: &str) -> bool {
    let requests = f.model.requests.lock().unwrap();
    requests
        .iter()
        .flatten()
        .flat_map(|m| &m.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error,
                ..
            } if tool_call_id == id => Some(*is_error),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for {id}"))
}

fn commit(n: u8) -> Value {
    json!({"kind": "commit_sha", "value": format!("{n:040x}")})
}

fn four_kinds() -> Value {
    json!([
        {"kind": "artifact", "id": format!("artifact-{}", "a".repeat(32))},
        {"kind": "pull_request", "repo": "turtton/evorch", "number": 1930},
        {"kind": "path", "path": "out/report.html"},
        {"kind": "url", "url": "https://example.test/a"}
    ])
}

// Given: a lane root that calls lane_report with references the tool does not accept
// When: each call runs
// Then: it is refused as an error, no report is stored and no notice is made
#[tokio::test]
async fn a_report_with_references_the_tool_does_not_accept_is_refused_and_leaves_nothing() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "refused").await;
    let nine = Value::Array(vec![json!({"kind": "path", "path": "a"}); 9]);
    for (n, refs) in [
        json!([{"kind": "video", "url": "https://example.test/v"}]),
        json!(["a plain string"]),
        json!([{"kind": "url", "url": "ftp://example.test/a"}]),
        json!([{"kind": "pull_request", "repo": "o/n", "number": 0}]),
        json!([{"kind": "pull_request", "repo": "o/n", "number": "7"}]),
        json!([{"kind": "artifact", "id": "artifact-1"}]),
        json!([{"kind": "path", "path": "a", "extra": true}]),
        nine,
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("refused-{n}");
        root_reports(
            &mut f,
            &lane,
            &id,
            json!({"status": "ready", "summary": "s", "artifact_revision": commit(1), "artifact_refs": refs}),
        )
        .await;
        assert!(result_is_error(&f, &id), "{id}");
    }
    let handle = f.storage.handle();
    assert_eq!(
        handle
            .lane(&lane.lane_id)
            .unwrap()
            .unwrap()
            .latest_report_seq,
        0
    );
    assert!(
        handle
            .lane_inbox("delivery-lead".into(), String::new())
            .unwrap()
            .is_empty()
    );
}

// Given: a lane root that reports twice with typed references, the first damaged afterwards
// When: the lead's batch is delivered
// Then: the damaged report's reference line says so and the other's does not, only the
//       readable report has a detail with the references as reported, and nothing is hidden
#[tokio::test]
async fn typed_references_survive_the_real_producer_and_a_damaged_report_is_flagged_by_its_line() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "typed").await;
    // The lane root reports while the lead's delivery is unbound, so nothing is delivered yet.
    let bound = f.runtime.shared.lanes.delivery.host.lock().unwrap().take();
    let first = json!([{"kind": "path", "path": "out/report.html"}]);
    for (n, refs) in [(1, first.clone()), (2, four_kinds())] {
        root_reports(
            &mut f,
            &lane,
            &format!("typed-{n}"),
            json!({"status": "ready", "summary": format!("report {n}"),
                   "artifact_revision": commit(n), "artifact_refs": refs}),
        )
        .await;
        assert!(!result_is_error(&f, &format!("typed-{n}")));
    }
    let handle = f.storage.handle();
    let inbox = handle
        .lane_inbox("delivery-lead".into(), String::new())
        .unwrap();
    let mut seqs: Vec<_> = inbox.iter().map(|n| n.report_seq).collect();
    seqs.sort();
    assert_eq!(seqs, [Some(1), Some(2)]);
    assert_eq!(f.receipts(), 0);
    let stored = handle.lane_report(&lane.lane_id, 2).unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&stored.artifact_refs).unwrap(),
        four_kinds()
    );

    damage_report_in_place(&f, &lane.lane_id, 1, MISMATCH);
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = bound;
    let _ = f.events.drain_pending_snapshot();
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 2 }
    );
    f.phase(lead, AgentRunPhase::Waiting).await;

    let lines = notice_lines(&f);
    let reference = |seq: u64| {
        lines
            .iter()
            .find(|line| line["report_seq"] == seq && line["notification_id"].is_string())
            .unwrap()
    };
    assert_eq!(reference(1)["report_err"], "decode");
    assert!(reference(2).get("report_err").is_none());
    let details: Vec<_> = lines
        .iter()
        .filter(|line| line["report"].is_object())
        .collect();
    assert_eq!(details.len(), 1, "{details:?}");
    assert_eq!(details[0]["report"]["report_seq"], 2);
    assert_eq!(details[0]["report"]["artifact_refs"], four_kinds());

    let listed = handle
        .lane_list(storage::lanes::LaneListRequest {
            lead_thread_id: "delivery-lead".into(),
            policy: None,
            cursor: None,
            limit: 20,
            include_closed: false,
        })
        .unwrap();
    assert!(!listed.items[0].latest_report_unreadable);
    assert_eq!(f.receipts(), 2);
}

// Given: nineteen Ready notices, eighteen of them damaged, and a user's answer as long as the
//        claim's budget allows, all for a lead that is waiting
// When: the batch is delivered
// Then: every reference line is there, exactly the damaged ones carry the flag, the answer is
//       whole, and the body still fits one page: the flag costs the reserve, never a line
#[tokio::test]
async fn a_batch_of_damaged_reports_fits_the_page_with_every_flag_and_the_whole_answer() {
    super::integration::MANUAL_SOURCES
        .scope((), page_with_every_flag())
        .await;
}

async fn page_with_every_flag() {
    use storage::lane_delivery::{
        LANE_DELIVERY_HEADER_RESERVE_BYTES, LANE_DELIVERY_PAGE_BYTES, LANE_DELIVERY_PAGE_MAX,
        LANE_USER_ANSWER_FRAME_RESERVE_BYTES,
    };
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "page").await;
    f.question(&lane, 0);
    let queued = f
        .storage
        .handle()
        .lane_questions("delivery-lead".into(), None)
        .unwrap()
        .questions
        .remove(0);
    f.storage
        .handle()
        .mutate_lane_question_group(storage::lane_delivery::LaneGroupMutation {
            lane_id: lane.lane_id.clone(),
            group_id: Fixture::question_group(&lane, 0),
            lead_thread_id: "delivery-lead".into(),
            expected_management_revision: queued.management_revision.unwrap(),
            expected_routing_revision: queued.routing_revision,
            operation_id: "to-user".into(),
            action: storage::lane_delivery::LaneGroupAction::RouteToUser { note: None },
            at_ns: 100,
        })
        .unwrap();
    for revision in 1..=19 {
        f.report(&lane, Some(revision), LaneStatus::Ready);
    }
    for seq in 1..=18 {
        damage_report_in_place(&f, &lane.lane_id, seq, MISMATCH);
    }
    let handle = f.storage.handle();
    let ready: Vec<_> = handle
        .lane_inbox("delivery-lead".into(), String::new())
        .unwrap();
    assert_eq!(
        ready.len(),
        19,
        "the question notice is obsolete once routed"
    );

    // The longest answer the claim still takes with all twenty references: a probe of the
    // answer's notice whose every field is at least as long as the real one, and a margin.
    let mut probe = ready[0].clone();
    probe.notification_id = format!("ln-{}", "f".repeat(64));
    probe.kind = LaneNotificationKind::UserAnswered {
        question_id: Fixture::question_id(&lane, 0),
        routing_revision: u64::MAX,
    };
    probe.report_seq = None;
    probe.management_revision = u64::MAX;
    probe.created_at_ns = i64::MAX;
    let references = serde_json::to_string(&(&ready, &probe)).unwrap().len();
    let budget = LANE_DELIVERY_PAGE_BYTES - LANE_DELIVERY_HEADER_RESERVE_BYTES;
    let length = budget - references - LANE_USER_ANSWER_FRAME_RESERVE_BYTES - 64;
    assert!(length <= storage::MAX_USER_ANSWER_BYTES);
    let answer = "a".repeat(length);
    f.runtime
        .answer_user_question(&Fixture::question_id(&lane, 0), &answer)
        .unwrap();

    let inbox = handle
        .lane_inbox("delivery-lead".into(), String::new())
        .unwrap();
    assert_eq!(inbox.len(), 20);
    let _ = f.events.drain_pending_snapshot();
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 20 }
    );
    assert_eq!(f.receipts(), 20);
    f.phase(lead, AgentRunPhase::Waiting).await;

    let body = notice_body(&f);
    assert!(body.len() <= LANE_DELIVERY_PAGE_BYTES, "{}", body.len());
    let lines = notice_lines(&f);
    let references: Vec<_> = lines
        .iter()
        .filter(|line| line["notification_id"].is_string())
        .collect();
    assert_eq!(references.len(), LANE_DELIVERY_PAGE_MAX);
    for line in &references {
        let seq = line["report_seq"].as_u64();
        let flagged = line.get("report_err") == Some(&json!("decode"));
        assert_eq!(flagged, seq.is_some_and(|seq| seq <= 18), "{line}");
    }
    assert!(body.contains(&answer), "the whole answer");
    assert!(body.contains(&format!("{} UTF-8 bytes", answer.len())));
    assert!(
        lines.iter().all(|line| line["report"]["report_seq"]
            .as_u64()
            .is_none_or(|seq| seq == 19)),
        "no detail of a damaged report"
    );

    // The page is full to the reserve: a separate line per damaged report (the form this
    // replaces) would not have fitted next to the flags' worth of room that is left.
    let details: usize = body
        .lines()
        .filter(|line| line.starts_with(r#"{"notification""#))
        .map(|line| line.len() + 1)
        .sum();
    let room = LANE_DELIVERY_PAGE_BYTES - (body.len() - details);
    let separate = format!(
        r#"{{"lane_id":"{}","report_seq":1,"report_unreadable":true}}"#,
        lane.lane_id
    )
    .len()
        + 1;
    assert!(
        room < 18 * separate,
        "{room} is room for {} lines",
        room / separate
    );
    assert!(
        LANE_REPORT_DECODE_MARK.len() * LANE_DELIVERY_PAGE_MAX
            <= LANE_DELIVERY_HEADER_RESERVE_BYTES
    );
}
