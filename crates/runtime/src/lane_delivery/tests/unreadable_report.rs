//! One lane whose latest report no longer decodes must not hide the lead's other lanes or block
//! their notices (#1880). Every wait below is a lifecycle event or an explicit drive.
use super::*;
use crate::lane_close::HumanLaneCloseRequest;
use crate::lane_management::LaneHumanContext;
use storage::lane_delivery::LaneDestinationAction;

/// A later report row that does not decode becomes the lane's latest (reports are immutable, so
/// a bad row can only be appended as a later one). It creates no notification.
/// A well-formed value of the wrong type: it does not decode as any reference.
pub(super) const MISMATCH: &str = r#"[{"kind":"pull_request","repo":"o/n","number":"7"}]"#;

/// What the stored references of a damaged report can be: not JSON at all, or JSON of the wrong
/// type.
pub(super) const DAMAGE: [&str; 2] = ["not json", MISMATCH];

fn append_undecodable_report(f: &Fixture, lane_id: &str, damage: &str) {
    f.sql(&format!(
        "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,\
             summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) \
         SELECT lane_id,latest_report_seq+1,management_revision,brief_revision,'working','s',\
             '{damage}',0,'[]','lane_agent',4 FROM lanes WHERE lane_id='{lane_id}';
         UPDATE lanes SET latest_report_seq=latest_report_seq+1 WHERE lane_id='{lane_id}';"
    ));
}

/// Makes the stored report `seq` of the lane undecodable in place, as another build's row would
/// be. The immutability trigger is dropped and restored in one transaction, never left off.
pub(super) fn damage_report_in_place(f: &Fixture, lane_id: &str, seq: u64, damage: &str) {
    let mut conn = rusqlite::Connection::open(&f.config.db_path).unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let trigger: String = tx
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='lane_reports_immutable'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    tx.execute_batch("DROP TRIGGER lane_reports_immutable")
        .unwrap();
    assert_eq!(
        tx.execute(
            "UPDATE lane_reports SET artifact_refs_json=?3 WHERE lane_id=?1 AND report_seq=?2",
            rusqlite::params![lane_id, seq, damage],
        )
        .unwrap(),
        1
    );
    tx.execute_batch(&trigger).unwrap();
    tx.commit().unwrap();
}

#[tokio::test]
async fn one_undecodable_latest_report_leaves_the_other_lanes_collectable_closable_and_resumable() {
    for damage in DAMAGE {
        leaves_the_other_lanes_usable(damage).await;
    }
}

async fn leaves_the_other_lanes_usable(damage: &str) {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let a = f.lane(lead, "broken").await;
    let b = f.lane(lead, "healthy").await;
    f.report(&a, Some(1), LaneStatus::Ready);
    f.report(&b, Some(1), LaneStatus::Ready);
    append_undecodable_report(&f, &a.lane_id, damage);
    let handle = f.storage.handle();

    // The broken lane stays managed and is not terminal, so wait keeps it.
    let (managed, terminal) = f.runtime.lane_collection_state(lead).unwrap();
    assert_eq!(
        managed.iter().cloned().collect::<Vec<_>>(),
        [a.lane_id.clone(), b.lane_id.clone()]
    );
    assert_eq!(
        terminal,
        std::collections::BTreeSet::from([b.lane_id.clone()])
    );
    f.runtime.refresh_wait_lanes(lead);
    assert_eq!(
        f.runtime.wait_lanes(lead),
        [a.lane_id.clone(), b.lane_id.clone()]
    );

    // The lead's chat can still be continued.
    f.runtime.explicitly_resume_lane_delivery(lead).unwrap();

    // The healthy lane closes; the broken one is refused with a clear code.
    let close = |lane: &crate::lanes::LaneOpened, request_revision: u64| HumanLaneCloseRequest {
        lane_id: lane.lane_id.clone(),
        ready_seq: Some(1),
        expected_management_revision: handle
            .lane(&lane.lane_id)
            .unwrap()
            .unwrap()
            .management_revision,
        expected_request_revision: request_revision,
        discard: false,
        note: "checked".into(),
        surface: "test".into(),
        client_id: None,
    };
    let healthy = handle.lane_close_context(b.lane_id.clone()).unwrap();
    f.runtime
        .close_lane_from_host(LaneHumanContext, close(&b, healthy.request_revision))
        .unwrap();
    let listed = handle
        .lane_list(storage::lanes::LaneListRequest {
            lead_thread_id: "delivery-lead".into(),
            policy: None,
            cursor: None,
            limit: 20,
            include_closed: true,
        })
        .unwrap();
    let broken = listed
        .items
        .iter()
        .find(|i| i.lane_id == a.lane_id)
        .unwrap();
    assert!(broken.latest_report_unreadable);
    let error = f
        .runtime
        .close_lane_from_host(LaneHumanContext, close(&a, broken.request_revision))
        .unwrap_err();
    assert_eq!(error.code, "lane_records_unreadable", "{error}");

    // The broken lane's own chat continues: its notice cannot be verified, so none is used up.
    let lane = handle.lane(&a.lane_id).unwrap().unwrap();
    handle
        .bind_lane_delivery_destination(
            a.thread_id.clone(),
            0,
            storage::lane_delivery::LaneDeliveryOwner {
                root_run_id: a.root_run_id.to_string(),
                generation: lane.generation,
            },
            LaneDestinationAction::Bind,
        )
        .unwrap();
    f.runtime
        .explicitly_resume_lane_delivery(a.root_run_id)
        .unwrap();
}

#[tokio::test]
async fn a_batch_with_an_undecodable_report_still_delivers_the_others() {
    for damage in DAMAGE {
        delivers_the_others(damage).await;
    }
}

async fn delivers_the_others(damage: &str) {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let a = f.lane(lead, "broken").await;
    let b = f.lane(lead, "healthy").await;
    f.finish(lead).await;
    f.report(&a, Some(1), LaneStatus::Ready);
    f.report(&b, Some(1), LaneStatus::Ready);
    let handle = f.storage.handle();

    // Precondition: A's notice points at A's latest report, and that row no longer decodes.
    let seq = handle.lane(&a.lane_id).unwrap().unwrap().latest_report_seq;
    let inbox = handle
        .lane_inbox("delivery-lead".into(), String::new())
        .unwrap();
    assert_eq!(
        inbox
            .iter()
            .find(|n| n.lane_id == a.lane_id)
            .unwrap()
            .report_seq,
        Some(seq)
    );
    damage_report_in_place(&f, &a.lane_id, seq, damage);
    let error = handle.lane_report(&a.lane_id, seq).unwrap_err();
    assert!(error.is_data_decode_error(), "{error:?}");

    // One claim holds both notices; the broken detail is dropped, nothing else.
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 2 }
    );
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(
        f.runtime.inspect_agent(lead).unwrap().phase,
        AgentRunPhase::Done
    );
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(f.receipts(), 2);

    let lines: Vec<serde_json::Value> = {
        let requests = f.model.requests.lock().unwrap();
        let notices: Vec<&String> = requests
            .last()
            .unwrap()
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                ContentBlock::Text { text } if text.starts_with(LANE_NOTICE_HEADER) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1);
        notices[0]
            .lines()
            .filter(|line| line.starts_with('{'))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let detail_lane = |id: &str| {
        lines
            .iter()
            .filter(|line| line["report"]["lane_id"] == id)
            .count()
    };
    assert_eq!(detail_lane(&b.lane_id), 1);
    assert_eq!(detail_lane(&a.lane_id), 0);
    assert!(
        lines.iter().any(
            |line| line["lane_id"] == a.lane_id.as_str() && line["notification_id"].is_string()
        ),
        "A stays delivered by reference"
    );
    // The reference says A's report is unreadable; B's, which was merely read, says nothing.
    let reference = |id: &str| {
        lines
            .iter()
            .find(|line| line["lane_id"] == id && line["notification_id"].is_string())
            .unwrap()
    };
    assert_eq!(reference(&a.lane_id)["report_err"], "decode");
    assert!(reference(&b.lane_id).get("report_err").is_none());

    // B was credited by its detail; A was not, so it still has to be collected.
    let mut budget = crate::budget_tracker::BudgetCounters::default();
    budget.spawn_credits = f.credits(lead);
    assert!(budget.spawn_credits.lane_presentations.is_empty());
    assert!(!budget.mark_lane_completed(&b.lane_id));
    assert!(budget.mark_lane_completed(&a.lane_id));

    // The batch is acknowledged: a second drive delivers nothing and changes nothing.
    let sent = f.model.requests.lock().unwrap().len();
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(f.receipts(), 2);
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(f.model.requests.lock().unwrap().len(), sent);
}

/// A second core over the same ledger, with nothing remembered of the first.
fn restarted_core(f: &Fixture) -> AgentRuntime {
    let bus = Arc::new(EventBus::new(16384));
    AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&f.config, f.storage.handle()).unwrap())
}

/// A creation intent a crash left: a lane of the lead whose root never started.
fn unstarted(f: &Fixture, lead: RunId, lane_id: &str) {
    f.storage
        .handle()
        .create_lane(storage::lanes::NewLane {
            lane_id: lane_id.into(),
            thread_id: format!("{lane_id}-thread"),
            origin_thread_id: "delivery-lead".into(),
            origin_run_id: lead.to_string(),
            creation_key: format!("{lane_id}-call"),
            brief: event_bus::LaneBrief {
                verification_requirements: Default::default(),
                objective: lane_id.into(),
                inputs: vec![],
                deliverables: vec![],
                acceptance_criteria: vec!["review".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: event_bus::LanePolicy::Attached,
            },
            start_seed: format!(r#"{{"run_id":"{}"}}"#, f.runtime.shared.run_ids.next()),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
}

fn lead_inputs(f: &Fixture) -> String {
    let requests = f.model.requests.lock().unwrap();
    requests
        .last()
        .unwrap()
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn notices_of(f: &Fixture, lane_id: &str) -> usize {
    rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM lane_notifications WHERE lane_id=?1",
            [lane_id],
            |row| row.get(0),
        )
        .unwrap()
}

// Given: before the core starts, an unstarted lane whose row does not decode, another such lane
//        that is detached, and a healthy lane of the same lead with a Ready report
// When: a restarted core runs its startup recovery and delivers what is pending
// Then: the lead receives the failure of its unreadable lane along with the healthy report, is
//       told nothing of the detached one, and is not told again by a later scan or core
#[tokio::test]
async fn the_lead_is_told_of_a_lane_that_was_unreadable_before_startup() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let healthy = f.lane(lead, "healthy").await;
    f.finish(lead).await;
    f.report(&healthy, Some(1), LaneStatus::Ready);
    unstarted(&f, lead, "unreadable");
    unstarted(&f, lead, "orphaned");
    f.sql(
        "UPDATE lanes SET brief_json='not json' WHERE lane_id IN ('unreadable','orphaned');
         UPDATE lanes SET lead_thread_id=NULL, policy='detached' WHERE lane_id='orphaned';",
    );

    let restarted = restarted_core(&f);
    assert!(restarted.recover_unstarted_lanes().unwrap().is_empty());
    *restarted.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    restarted.drive_pending_lane_deliveries().await.unwrap();
    restarted.wait(lead).await.unwrap();

    assert_eq!(f.receipts(), 2);
    let received = lead_inputs(&f);
    assert!(received.contains(r#""lane_id":"unreadable""#), "{received}");
    assert!(
        received.contains("lane_record_unreadable_so_the_lane_was_not_started"),
        "{received}"
    );
    assert!(received.contains(&healthy.lane_id), "{received}");
    assert!(!received.contains("orphaned"), "{received}");
    assert_eq!(notices_of(&f, "orphaned"), 0);

    assert!(restarted.recover_unstarted_lanes().unwrap().is_empty());
    let again = restarted_core(&f);
    assert!(again.recover_unstarted_lanes().unwrap().is_empty());
    *again.shared.lanes.delivery.host.lock().unwrap() = Some(host);
    assert_eq!(
        again.drive_lane_deliveries("delivery-lead").await.unwrap(),
        LaneDeliveryOutcome::Empty
    );
    assert_eq!(notices_of(&f, "unreadable"), 1);
}
