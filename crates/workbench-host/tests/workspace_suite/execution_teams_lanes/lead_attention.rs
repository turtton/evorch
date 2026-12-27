//! `ListLeadAttention`, the one-lane `GetLane` and the report preview of a lane summary, over a
//! real runtime and SQLite. Questions, reports and Stops are written through the ledger; only
//! the damage a test needs is injected with SQL.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use event_bus::lane::{LaneDeliveryBinding, QuestionRequester};
use sha2::{Digest, Sha256};
use storage::lane_delivery::{LaneDeliveryOwner, LaneDestinationAction};
use workbench_protocol::errors::{ErrorCode, WorkbenchError};
use workbench_protocol::lane_attention::{
    LaneAttentionCursor, LaneAttentionGroup, LaneAttentionKind, LaneAttentionSource as Source,
    LeadAttentionPage,
};
use workbench_protocol::namespaces::lanes::{LaneAttentionTag, LaneDetail, ListLeadAttention};

/// A lane created through the ledger alone. No root run is started for it, so no monitor of the
/// runtime observes a stall on it behind the test.
struct L {
    lane_id: String,
    thread_id: String,
    run: String,
}

impl Fixture {
    // Keep queued notices pending: the delivery worker's startup scan can otherwise bind
    // the lead between stop_destination's epoch read and Stop, or claim the notices.
    async fn with_manual_delivery() -> Self {
        Self::build(0, false, true).await
    }

    fn lead_page(
        &self,
        lead: &str,
        after: Option<&LaneAttentionCursor>,
    ) -> Result<LeadAttentionPage, WorkbenchError> {
        match self.query(Query::Lanes(LanesQuery::ListLeadAttention(
            ListLeadAttention {
                lead_thread: ThreadId::new(lead).unwrap(),
                after: after.cloned(),
            },
        )))? {
            QueryReply::Lanes(LanesReply::LeadAttention(page)) => Ok(*page),
            other => panic!("{other:?}"),
        }
    }

    fn detail(&self, lane: &str) -> Result<LaneDetail, WorkbenchError> {
        match self.query(Query::Lanes(LanesQuery::GetLane {
            lane_id: LaneId::new(lane).unwrap(),
        }))? {
            QueryReply::Lanes(LanesReply::Lane(detail)) => Ok(*detail),
            other => panic!("{other:?}"),
        }
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("host.db")).unwrap()
    }

    /// A question of lane `lane`'s root, routed to the lead through the ledger.
    fn ask(&self, lane: &L, nonce: &str) -> String {
        let run = lane.run.clone();
        let question = event_bus::UserQuestion::new_single(
            nonce,
            &run,
            &run,
            &format!("chat:Orchestrator:{}", lane.thread_id),
            "choose scope",
            vec![],
            true,
        );
        self.storage
            .handle()
            .create_lane_question(
                lane.lane_id.clone(),
                question.clone(),
                QuestionRequester {
                    run_id: run.clone(),
                    root_run_id: run,
                    thread_id: lane.thread_id.clone(),
                },
                LaneDeliveryBinding::Bound,
                2,
            )
            .unwrap();
        question.id
    }

    fn report_input(status: &str, summary: &str) -> event_bus::lane::LaneReportInput {
        serde_json::from_value(
            json!({"status": status, "summary": summary, "producer": "lane_agent"}),
        )
        .unwrap()
    }

    fn report(&self, lane: &L, status: &str, summary: &str) {
        self.storage
            .handle()
            .append_lane_report(&lane.lane_id, 1, Self::report_input(status, summary), 50)
            .unwrap();
    }

    /// A report that also queues a notice for the lane's lead.
    fn report_with_notice(&self, lane: &L, status: &str, summary: &str) {
        self.storage
            .handle()
            .append_lane_report_with_delivery(
                lane.lane_id.clone(),
                1,
                Self::report_input(status, summary),
                50,
            )
            .unwrap();
    }

    /// Stops the delivery destination `thread` (bound with the lead's root when never bound).
    fn stop_destination(&self, thread: &str) {
        let handle = self.storage.handle();
        let fallback = LaneDeliveryOwner {
            root_run_id: self.lead.to_string(),
            generation: 1,
        };
        let (epoch, owner) = match handle.lane_delivery_destination(thread.into()).unwrap() {
            Some(destination) => (destination.epoch, destination.owner.unwrap_or(fallback)),
            None => (0, fallback),
        };
        handle
            .bind_lane_delivery_destination(
                thread.into(),
                epoch,
                owner,
                LaneDestinationAction::Stop,
            )
            .unwrap();
    }

    /// An active recovery episode of `destination` (which must have a delivery row).
    fn recovery(&self, destination: &str, episode_id: &str, last_attempt: &str) {
        self.sql()
            .execute(
                "INSERT INTO lane_recovery_episodes(episode_id,destination_thread_id,\
                 saved_root_run_id,stable_recovery_target,attempts,last_attempt_at_ns,state,revision) \
                 VALUES (?1,?2,'root','target',1,?3,'retryable',1)",
                rusqlite::params![episode_id, destination, last_attempt],
            )
            .unwrap();
    }

    /// A lane created through the ledger alone: no root run is started for it.
    fn ledger_lane(&self, lane_id: &str, n: usize) -> L {
        self.storage
            .handle()
            .create_lane(storage::lanes::NewLane {
                lane_id: lane_id.into(),
                thread_id: format!("thread-ledger-{n}"),
                origin_thread_id: "lead".into(),
                origin_run_id: self.lead.to_string(),
                creation_key: format!("ledger-{n}"),
                brief: brief("objective"),
                start_seed: "seed".into(),
                project_id: None,
                project_root: None,
                title: None,
                at_ns: 1,
            })
            .unwrap();
        L {
            lane_id: lane_id.into(),
            thread_id: format!("thread-ledger-{n}"),
            run: format!("run-ledger-{n}"),
        }
    }

    fn ledger_lanes(&self, count: usize) -> Vec<L> {
        (0..count)
            .map(|n| self.ledger_lane(&format!("lane-{n:02}"), n))
            .collect()
    }

    fn damage_stall(&self, lane: &L, payload: &str) {
        self.sql()
            .execute(
                "INSERT OR REPLACE INTO lane_stall_episodes(episode_id,lane_id,management_revision,\
                 progress_epoch,payload) SELECT ?2,lane_id,management_revision,progress_epoch,?3 \
                 FROM lanes WHERE lane_id=?1",
                rusqlite::params![lane.lane_id, "stall-1", payload],
            )
            .unwrap();
    }

    fn damage_latest_report(&self, lane: &L) {
        let id = &lane.lane_id;
        self.sql()
            .execute_batch(&format!(
                "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,\
                     status,summary,artifact_refs_json,needs_human,question_refs_json,producer,\
                     created_at_ns) \
                 SELECT lane_id,latest_report_seq+1,management_revision,brief_revision,'working','s',\
                     'not json',0,'[]','lane_agent',4 FROM lanes WHERE lane_id='{id}';
                 UPDATE lanes SET latest_report_seq=latest_report_seq+1 WHERE lane_id='{id}';"
            ))
            .unwrap();
    }
}

fn kinds(group: &LaneAttentionGroup) -> Vec<&'static str> {
    group
        .items
        .iter()
        .map(|item| match item.kind {
            LaneAttentionKind::QuestionPending { .. } => "question",
            LaneAttentionKind::Blocked { .. } => "blocked",
            LaneAttentionKind::RestoreFailed { .. } => "restore_failed",
            LaneAttentionKind::StopPending { .. } => "stop_pending",
            _ => "other",
        })
        .collect()
}

fn group_of<'a>(page: &'a LeadAttentionPage, lane: &str) -> &'a LaneAttentionGroup {
    page.groups
        .iter()
        .find(|group| group.lane.as_str() == lane)
        .unwrap_or_else(|| panic!("no group for {lane}"))
}

fn wire_error_code(result: Result<LeadAttentionPage, WorkbenchError>) -> ErrorCode {
    result.expect_err("a refusal").code
}

// Given: a lead with a lane that has a question, one that is Blocked and one that is silent
// When: the lead's attention is listed
// Then: one group per lane in id order, the silent one empty, and the page validates
#[tokio::test(flavor = "multi_thread")]
async fn a_lead_lists_every_lane_with_its_attention_in_lane_order() {
    let f = Fixture::new(0).await;
    let lanes = f.ledger_lanes(3);
    f.ask(&lanes[0], "h1");
    f.report(&lanes[1], "blocked", "stuck");
    let page = f.lead_page("lead", None).unwrap();
    page.validate().unwrap();
    assert!(page.next_after.is_none() && page.unlisted == 0);
    let ids: Vec<_> = lanes.iter().map(|l| l.lane_id.clone()).collect();
    let listed: Vec<_> = page
        .groups
        .iter()
        .map(|g| g.lane.as_str().to_owned())
        .collect();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(listed, sorted);
    assert_eq!(kinds(group_of(&page, &ids[0])), ["question"]);
    assert_eq!(kinds(group_of(&page, &ids[1])), ["blocked"]);
    assert!(group_of(&page, &ids[2]).items.is_empty());
    f.stop().await;
}

// Given: three lanes with ten questions each
// When: GetLane reads one of them
// Then: only that lane's items are listed
#[tokio::test(flavor = "multi_thread")]
async fn get_lane_lists_only_its_own_items() {
    let f = Fixture::new(0).await;
    let lanes = f.ledger_lanes(3);
    for (n, lane) in lanes.iter().enumerate() {
        for q in 0..10 {
            f.ask(lane, &format!("l{n}q{q:02}"));
        }
    }
    let detail = f.detail(&lanes[1].lane_id).unwrap();
    assert_eq!(detail.attention.len(), 10);
    assert!(
        detail
            .attention
            .iter()
            .all(|item| item.tag == LaneAttentionTag::QuestionPending)
    );
    assert!(detail.attention_unreadable.is_empty());
    f.stop().await;
}

// Given: a lane whose own thread is stopped only, then the lead stopped as well, holding notices
// When: GetLane reads it, and a second lane
// Then: `held` and the count describe the lead destination only; both Stops stay in the list
#[tokio::test(flavor = "multi_thread")]
async fn the_held_view_of_a_lane_describes_the_lead_destination_only() {
    let f = Fixture::with_manual_delivery().await;
    let lanes = f.ledger_lanes(2);
    let (own, other) = (&lanes[0], &lanes[1]);
    f.report_with_notice(&lanes[0], "blocked", "b");
    // (i) only the lane's own thread is stopped.
    f.stop_destination(&own.thread_id);
    f.recovery(&own.thread_id, "own-episode", "5");
    let detail = f.detail(&own.lane_id).unwrap();
    assert!(!detail.delivery.held);
    assert_eq!(detail.delivery.pending_count, 0);
    assert!(
        detail
            .attention
            .iter()
            .any(|i| i.tag == LaneAttentionTag::StopPending)
    );

    // (ii) and (iii): the lead is stopped as well; the lane's notices are held there.
    f.stop_destination("lead");
    let held: u64 = f
        .sql()
        .query_row(
            "SELECT COUNT(*) FROM lane_notifications WHERE lane_id=?1 \
             AND destination_thread_id='lead' AND state='pending'",
            [&own.lane_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(held > 0);
    let detail = f.detail(&own.lane_id).unwrap();
    assert!(detail.delivery.held);
    assert_eq!(u64::from(detail.delivery.pending_count), held);
    assert_eq!(
        detail
            .attention
            .iter()
            .filter(|i| i.tag == LaneAttentionTag::StopPending)
            .count(),
        2
    );
    let quiet = f.detail(&other.lane_id).unwrap();
    assert!(quiet.delivery.held, "the lead destination is stopped");
    assert_eq!(quiet.delivery.pending_count, 0);
    f.stop().await;
}

// Given: a 300-byte multibyte summary, a lane with no report, one whose report cannot be read
// When: the listing and a LaneChanged summary are read
// Then: the sequence and a preview cut on a character boundary at 256 bytes, or neither
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_summary_carries_the_report_sequence_and_a_bounded_preview() {
    let f = Fixture::new(0).await;
    let lanes = f.ledger_lanes(3);
    let long = "あ".repeat(100);
    f.report(&lanes[0], "working", &long);
    f.damage_latest_report(&lanes[1]);
    let page = f.lane_page(None, PageRequest::default());
    let shown = |lane: usize| {
        page.items
            .iter()
            .find(|item| item.lane_id.as_str() == lanes[lane].lane_id)
            .cloned()
            .unwrap()
    };
    let with_report = shown(0);
    assert_eq!(with_report.latest_report_seq.map(|s| s.0), Some(1));
    let preview = with_report.latest_report_preview.clone().unwrap();
    assert_eq!(preview.len(), 255);
    assert!(long.starts_with(&preview));
    for lane in [1, 2] {
        let silent = shown(lane);
        assert!(silent.latest_report_seq.is_none() && silent.latest_report_preview.is_none());
    }
    assert!(shown(1).latest_report_unreadable);
    let changed = workbench_host::areas::lanes::changed_summaries(
        &f.runtime,
        &event_bus::EventKind::Ledger(event_bus::LedgerEvent::LaneReportAppended {
            lane_id: lanes[0].lane_id.clone(),
            thread_id: lanes[0].thread_id.clone(),
            run_id: None,
            report_seq: 1,
            status: event_bus::lane::LaneStatus::Working,
            needs_human: false,
        }),
    );
    assert_eq!(changed.len(), 1);
    assert_eq!(
        changed[0].0.latest_report_preview.as_deref(),
        Some(preview.as_str())
    );
    f.stop().await;
}

// Given: 70 lanes created through the ledger
// When: the lead is walked, and cursors that are wrong in each way are presented
// Then: pages of 64 and 6 end with no cursor; a cursor of another lead, with another prefix, that
//   is not base64, or that names no lane is a conflict; a truncated one never skips a lane
#[tokio::test(flavor = "multi_thread")]
async fn the_lead_attention_cursor_resumes_a_walk_and_refuses_what_is_not_its_own() {
    let f = Fixture::new(0).await;
    for n in 0..70 {
        f.ledger_lane(&format!("lane-{n:02}"), n);
    }
    let first = f.lead_page("lead", None).unwrap();
    assert_eq!(first.groups.len(), 64);
    let cursor = first.next_after.clone().expect("more lanes follow");
    let second = f.lead_page("lead", Some(&cursor)).unwrap();
    assert_eq!(second.groups.len(), 6);
    assert!(second.next_after.is_none());
    assert_eq!(first.groups.last().unwrap().lane.as_str(), "lane-63");
    assert_eq!(second.groups[0].lane.as_str(), "lane-64");

    assert_eq!(
        wire_error_code(f.lead_page("another-lead", Some(&cursor))),
        ErrorCode::Conflict
    );
    let tag = Sha256::digest(b"lead");
    let cursor_of = |text: String| LaneAttentionCursor::new(text).unwrap();
    for wrong in [
        "lb1.AAAA".to_owned(),
        "la1.!!!".to_owned(),
        format!("la1.{}", URL_SAFE_NO_PAD.encode(&tag[..8])),
        format!("la1.{}", URL_SAFE_NO_PAD.encode([0u8; 3])),
    ] {
        assert_eq!(
            wire_error_code(f.lead_page("lead", Some(&cursor_of(wrong)))),
            ErrorCode::Conflict
        );
    }
    let text = cursor.as_str();
    let truncated = cursor_of(text[..text.len() - 2].to_owned());
    match f.lead_page("lead", Some(&truncated)) {
        Err(error) => assert_eq!(error.code, ErrorCode::Conflict),
        Ok(page) => assert!(page.groups[0].lane.as_str() <= "lane-64"),
    }
    f.stop().await;
}

// Given: a lane whose id is 200 bytes, which the wire cannot carry, before the others
// When: the lead is walked
// Then: it has no group but is counted, and the walk continues past it
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_the_wire_cannot_name_is_counted_and_the_walk_goes_on() {
    let f = Fixture::new(0).await;
    f.ledger_lane(&"a".repeat(200), 0);
    f.ledger_lane("lane-b", 1);
    let page = f.lead_page("lead", None).unwrap();
    assert_eq!(page.unlisted, 1);
    assert_eq!(page.groups.len(), 1);
    assert_eq!(page.groups[0].lane.as_str(), "lane-b");
    page.validate().unwrap();
    f.stop().await;
}

// Given: lanes `a-lane` and `z-lane`, each with 16 questions, a damaged lane with a plain id between
//   them, and a damaged lane whose id looks like a secret, then `zz-lane`
// When: the lead is walked, page by page
// Then: the plain damaged lane is a group that names the lane record; the secret-shaped one has no
//   group and is only counted in `unlisted`; no page, cursor or log line carries its id, and every
//   healthy lane is reached once
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_lane_with_a_secret_shaped_id_is_counted_and_never_named() {
    let (logs, _guard) = capture_logs();
    let secret = secret_shaped();
    let f = Fixture::new(0).await;
    let first = f.ledger_lane("a-lane", 0);
    f.ledger_lane("b-damaged", 1);
    f.ledger_lane(&secret, 2);
    let second = f.ledger_lane("z-lane", 3);
    f.ledger_lane("zz-lane", 4);
    for q in 0..16 {
        f.ask(&first, &format!("a{q:02}"));
        f.ask(&second, &format!("z{q:02}"));
    }
    for lane in ["b-damaged", secret.as_str()] {
        f.sql()
            .execute(
                "UPDATE lanes SET brief_json='not json' WHERE lane_id=?1",
                [lane],
            )
            .unwrap();
    }

    let mut pages = vec![f.lead_page("lead", None).unwrap()];
    while let Some(cursor) = pages.last().unwrap().next_after.clone() {
        let bytes = URL_SAFE_NO_PAD
            .decode(cursor.as_str().strip_prefix("la1.").unwrap())
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(&secret),
            "the cursor names the damaged lane"
        );
        pages.push(f.lead_page("lead", Some(&cursor)).unwrap());
    }
    let lanes: Vec<Vec<&str>> = pages
        .iter()
        .map(|page| page.groups.iter().map(|g| g.lane.as_str()).collect())
        .collect();
    assert_eq!(
        lanes,
        [vec!["a-lane"], vec!["b-damaged", "z-lane"], vec!["zz-lane"]]
    );
    assert_eq!(
        pages.iter().map(|p| p.unlisted).collect::<Vec<_>>(),
        [0, 1, 0]
    );
    assert_eq!(group_of(&pages[1], "b-damaged").unreadable, [Source::Lane]);
    assert!(group_of(&pages[1], "b-damaged").items.is_empty());
    for page in &pages {
        page.validate().unwrap();
        assert!(!serde_json::to_string(page).unwrap().contains(&secret));
    }
    let logged = logs.text();
    assert!(!logged.contains(&secret), "{logged}");
    f.stop().await;
}

// Given: a lane with a healthy question, a damaged stall payload and an unreadable report
// When: the lead's attention and the lane's detail are read
// Then: the question is listed and both damaged sources are named, in both
#[tokio::test(flavor = "multi_thread")]
async fn damage_in_one_source_is_named_and_the_rest_of_the_lane_is_still_read() {
    let f = Fixture::new(0).await;
    let lanes = f.ledger_lanes(2);
    let id = lanes[0].lane_id.clone();
    f.ask(&lanes[0], "damaged");
    f.damage_stall(&lanes[0], r#"{"a":1}"#);
    f.damage_latest_report(&lanes[0]);
    let page = f.lead_page("lead", None).unwrap();
    let group = group_of(&page, &id);
    assert_eq!(kinds(group), ["question"]);
    assert_eq!(group.unreadable, [Source::Report, Source::Stall]);
    let detail = f.detail(&id).unwrap();
    assert_eq!(detail.attention_unreadable, [Source::Report, Source::Stall]);
    assert_eq!(detail.attention.len(), 1);
    f.stop().await;
}

// Given: 18 questions of a lane, two of them with a route that cannot be read
// When: the lead's attention and the detail are read, and then one more question is added
// Then: 16 healthy ones are exactly the budget (nothing more), the 17th makes `more`
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_questions_do_not_use_the_item_budget_in_either_read() {
    let f = Fixture::new(0).await;
    let lanes = f.ledger_lanes(1);
    let id = lanes[0].lane_id.clone();
    let ids: Vec<_> = (0..18)
        .map(|q| f.ask(&lanes[0], &format!("q{q:02}")))
        .collect();
    for broken in &ids[..2] {
        f.sql()
            .execute(
                "UPDATE lane_question_routes SET payload='{}' WHERE question_id=?1",
                [broken],
            )
            .unwrap();
    }
    let page = f.lead_page("lead", None).unwrap();
    let group = group_of(&page, &id);
    assert_eq!((group.items.len(), group.more), (16, false));
    assert_eq!(group.unreadable, [Source::Questions]);
    assert_eq!(f.detail(&id).unwrap().attention.len(), 16);
    f.ask(&lanes[0], "q18");
    let page = f.lead_page("lead", None).unwrap();
    let group = group_of(&page, &id);
    assert_eq!((group.items.len(), group.more), (16, true));
    assert_eq!(f.detail(&id).unwrap().attention.len(), 16);
    f.stop().await;
}

// Given: one lane whose record cannot be decoded next to a healthy lane
// When: the lead's attention and the lanes' details are read
// Then: the broken lane is a group naming the lane record; its detail fails; the other is intact
#[tokio::test(flavor = "multi_thread")]
async fn an_undecodable_lane_record_is_one_group_and_fails_only_its_own_detail() {
    let f = Fixture::new(0).await;
    let lanes = f.ledger_lanes(2);
    let (broken, healthy) = (lanes[0].lane_id.clone(), lanes[1].lane_id.clone());
    f.report(&lanes[1], "blocked", "stuck");
    f.sql()
        .execute(
            "UPDATE lanes SET brief_json='not json' WHERE lane_id=?1",
            [&broken],
        )
        .unwrap();
    let page = f.lead_page("lead", None).unwrap();
    let group = group_of(&page, &broken);
    assert!(group.items.is_empty());
    assert_eq!(group.unreadable, [Source::Lane]);
    assert!(group.management_revision.is_some());
    assert_eq!(kinds(group_of(&page, &healthy)), ["blocked"]);
    assert!(f.detail(&broken).is_err());
    assert_eq!(f.detail(&healthy).unwrap().attention.len(), 1);
    f.stop().await;
}

// Given: a failure reference of 510 quotes and two letters, and one of 512 quotes
// When: the lead's attention is read
// Then: the first is listed whole and Delivery is not flagged; the second is dropped, Delivery is
//   flagged, and the destination's Stop and the other items stay
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_reference_is_kept_whole_or_its_item_is_dropped() {
    let f = Fixture::new(0).await;
    let lanes = f.ledger_lanes(1);
    let id = lanes[0].lane_id.clone();
    f.stop_destination("lead");
    f.ask(&lanes[0], "kept");
    let whole = format!("{}ab", "\"".repeat(510));
    f.recovery("lead", &whole, "5");
    let page = f.lead_page("lead", None).unwrap();
    let group = group_of(&page, &id);
    assert!(group.unreadable.is_empty());
    let found: Vec<_> = group
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            LaneAttentionKind::RestoreFailed { failure_ref, .. } => Some(failure_ref.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(found, [whole]);

    f.sql()
        .execute(
            "UPDATE lane_recovery_episodes SET episode_id=?1",
            ["\"".repeat(512)],
        )
        .unwrap();
    let page = f.lead_page("lead", None).unwrap();
    let group = group_of(&page, &id);
    assert_eq!(group.unreadable, [Source::Delivery]);
    let mut found = kinds(group);
    found.sort_unstable();
    assert_eq!(found, ["question", "stop_pending"]);
    f.stop().await;
}

// Given: a lane whose close payload cannot be decoded
// When: GetLane reads it
// Then: it succeeds, names the report source, shows no close, and keeps the other items
#[tokio::test(flavor = "multi_thread")]
async fn an_undecodable_close_is_named_and_does_not_fail_the_detail() {
    let f = Fixture::new(0).await;
    let lanes = f.ledger_lanes(1);
    let id = lanes[0].lane_id.clone();
    f.ask(&lanes[0], "close");
    f.sql()
        .execute_batch(&format!(
            "INSERT INTO lane_closes(close_id,lane_id,verification_id,kind,payload) \
             VALUES ('close-1','{id}',NULL,'lead_closed','{{}}'); \
             UPDATE lanes SET current_close_id='close-1' WHERE lane_id='{id}';"
        ))
        .unwrap();
    let detail = f.detail(&id).unwrap();
    assert_eq!(detail.attention_unreadable, [Source::Report]);
    assert!(detail.summary.current_close.is_none());
    assert_eq!(detail.attention.len(), 1);
    f.stop().await;
}

// Given: a stopped lead whose delivery record (owner) cannot be decoded, holding notices
// When: GetLane reads a lane of it
// Then: it succeeds, names delivery, and still reports the held notices from the Stop item
#[tokio::test(flavor = "multi_thread")]
async fn an_undecodable_lead_destination_is_named_and_keeps_the_held_notices() {
    let f = Fixture::with_manual_delivery().await;
    let lanes = f.ledger_lanes(1);
    let id = lanes[0].lane_id.clone();
    f.report_with_notice(&lanes[0], "blocked", "needs help");
    f.stop_destination("lead");
    f.sql()
        .execute(
            "UPDATE lane_delivery_destinations SET owner_json='nope' WHERE thread_id='lead'",
            [],
        )
        .unwrap();
    let detail = f.detail(&id).unwrap();
    assert_eq!(detail.attention_unreadable, [Source::Delivery]);
    assert!(detail.delivery.held);
    assert!(detail.delivery.pending_count > 0);
    f.stop().await;
}

// Given: a database failure while the close is read (the table is gone)
// When: GetLane reads the lane
// Then: it fails with the storage error instead of answering with no close
#[tokio::test(flavor = "multi_thread")]
async fn a_database_failure_reading_the_close_fails_the_detail() {
    let f = Fixture::new(0).await;
    let lanes = f.ledger_lanes(1);
    let id = lanes[0].lane_id.clone();
    f.sql()
        .execute_batch("ALTER TABLE lane_closes RENAME TO lane_closes_x")
        .unwrap();
    assert!(f.detail(&id).is_err());
    f.stop().await;
}
