//! `ListLaneRecordIssues` over a real runtime and SQLite. Notices, instructions, closes and
//! moves are written through the ledger; only the damage a test needs is injected with SQL.
use super::lead_attention::L;
use super::*;
use event_bus::lane::{LaneNotification, LaneNotificationKind};
use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
use storage::lane_instructions::{
    LaneInstructionAction, LaneInstructionActor, LaneInstructionRequest,
};
use storage::lane_management as ledger;
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::namespaces::lanes::{
    LaneNoticeIssue, LaneNoticeProblem, LaneNoticeReceipt, LaneNoticeState, LaneRecordIssue,
    LaneRecordIssueKind, ListLaneRecordIssues,
};
use workbench_protocol::wire::Sequence;

impl Fixture {
    fn record_page(
        &self,
        thread: &str,
        page: PageRequest,
    ) -> Result<Page<LaneRecordIssue>, WorkbenchError> {
        match self.query(Query::Lanes(LanesQuery::ListLaneRecordIssues(
            ListLaneRecordIssues {
                thread: ThreadId::new(thread).unwrap(),
                page,
            },
        )))? {
            QueryReply::Lanes(LanesReply::LaneRecordIssues(page)) => Ok(page),
            other => panic!("{other:?}"),
        }
    }

    /// Lanes of the lead, each with one Ready notice queued for it.
    fn noticed_lanes(&self, count: usize) -> Vec<L> {
        (0..count)
            .map(|n| {
                let lane = self.ledger_lane(&format!("lane-{n:02}"), n);
                self.report_with_notice(&lane, "ready", "done");
                lane
            })
            .collect()
    }

    fn notice_of(&self, lane: &L) -> String {
        self.sql()
            .query_row(
                "SELECT notification_id FROM lane_notifications WHERE lane_id=?1",
                [&lane.lane_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn damage_notice(&self, id: &str, assignment: &str) {
        let changed = self
            .sql()
            .execute(
                &format!("UPDATE lane_notifications SET {assignment} WHERE notification_id=?1"),
                [id],
            )
            .unwrap();
        assert_eq!(changed, 1, "{assignment}");
    }

    /// A canonical payload whose kind has no semantic key: a Failed notice with no episode.
    fn empty_episode(&self, id: &str) {
        let payload: String = self
            .sql()
            .query_row(
                "SELECT payload FROM lane_notifications WHERE notification_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        let mut notice: LaneNotification = serde_json::from_str(&payload).unwrap();
        notice.kind = LaneNotificationKind::Failed {
            episode: String::new(),
            revision: None,
        };
        self.sql()
            .execute(
                "UPDATE lane_notifications SET event_kind='failed',payload=?2 WHERE notification_id=?1",
                rusqlite::params![id, serde_json::to_string(&notice).unwrap()],
            )
            .unwrap();
    }

    /// The first instruction of a started ledger lane, sent by the lead.
    fn instruct(&self, lane: &L, operation: &str) -> String {
        self.storage
            .handle()
            .apply_lane_instruction(
                LaneInstructionRequest {
                    operation_id: operation.into(),
                    lane_id: lane.lane_id.clone(),
                    expected_management_revision: 1,
                    expected_brief_revision: 1,
                    action: LaneInstructionAction::Supplement {
                        message: operation.into(),
                    },
                },
                LaneInstructionActor {
                    thread_id: "lead".into(),
                    root_run_id: self.lead.to_string(),
                },
                4,
            )
            .unwrap()
            .notification_id
            .unwrap()
    }

    fn started_ledger_lane(&self) -> L {
        let lane = self.ledger_lane("lane-00", 0);
        self.storage
            .handle()
            .start_lane_run(&lane.lane_id, 0, &lane.run, 2)
            .unwrap();
        lane
    }
}

fn lane_ids(page: &Page<LaneRecordIssue>) -> Vec<String> {
    page.items
        .iter()
        .map(|item| item.lane_id.as_ref().unwrap().as_str().to_owned())
        .collect()
}
fn notice(item: &LaneRecordIssue) -> &LaneNoticeIssue {
    match &item.issue {
        LaneRecordIssueKind::Notice(notice) => notice,
        other => panic!("{other:?}"),
    }
}

// Given: 33 damaged notices interleaved with 40 readable ones
// When: the lead reads the problems a page of 32 at a time
// Then: the two pages hold exactly the damaged ones, in order
#[tokio::test(flavor = "multi_thread")]
async fn h1_damaged_notices_page_past_the_first_32_and_readable_ones_never_show() {
    let f = Fixture::with_manual_delivery().await;
    let lanes = f.noticed_lanes(73);
    let damaged: Vec<&L> = lanes.iter().step_by(2).take(33).collect();
    // One of them fails only in the semantic check, which must not fail the query.
    f.empty_episode(&f.notice_of(damaged[0]));
    for lane in &damaged[1..] {
        f.damage_notice(&f.notice_of(lane), "payload=X'00'");
    }

    let first = f.record_page("lead", page_request(32, None)).unwrap();
    assert_eq!(first.items.len(), 32);
    let second = f
        .record_page("lead", page_request(32, first.next_cursor.clone()))
        .unwrap();
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.next_cursor, None);
    assert_eq!(second.snapshot_revision, first.snapshot_revision);
    assert_eq!(
        [lane_ids(&first), lane_ids(&second)].concat(),
        damaged
            .iter()
            .map(|lane| lane.lane_id.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(notice(&first.items[0]).reason, LaneNoticeProblem::Mismatch);
    assert_eq!(
        notice(&first.items[1]).reason,
        LaneNoticeProblem::Unreadable
    );
}

// Given: a first page with a cursor
// When: another notice is damaged, a listed one changes state, or the lane is moved
// Then: the next page is a Conflict and a fresh first page has another revision
#[tokio::test(flavor = "multi_thread")]
async fn h2_a_change_between_pages_makes_the_cursor_stale() {
    type Change = fn(&Fixture, &[L]);
    let changes: [(&str, Change); 3] = [
        ("another damaged notice", |f, lanes| {
            f.damage_notice(&f.notice_of(&lanes[3]), "payload=X'00'");
        }),
        ("a listed notice changes state", |f, lanes| {
            f.damage_notice(&f.notice_of(&lanes[0]), "state='acked'");
        }),
        ("a move", |f, lanes| move_to_lead2(f, &lanes[0])),
    ];
    for (case, change) in changes {
        let f = Fixture::with_manual_delivery().await;
        let lanes = f.noticed_lanes(4);
        for lane in &lanes[..3] {
            f.damage_notice(&f.notice_of(lane), "payload=X'00'");
        }
        let first = f.record_page("lead", page_request(2, None)).unwrap();
        assert!(first.next_cursor.is_some(), "{case}");

        change(&f, &lanes);

        let stale = f
            .record_page("lead", page_request(2, first.next_cursor.clone()))
            .unwrap_err();
        assert_eq!(stale.code, ErrorCode::Conflict, "{case}");
        let fresh = f.record_page("lead", page_request(2, None)).unwrap();
        assert_ne!(fresh.snapshot_revision, first.snapshot_revision, "{case}");
    }
}

fn move_to_lead2(f: &Fixture, lane: &L) {
    let thread = |id: &str, root: &str| storage::threads::ThreadUpsert {
        thread_id: id.into(),
        root_run_id: Some(root.into()),
        chat_role: Some("Orchestrator".into()),
        project_id: Some("project-1".into()),
        ..Default::default()
    };
    let handle = f.storage.handle();
    handle
        .upsert_threads_host(&[
            thread(&lane.thread_id, &lane.run),
            thread("lead", &f.lead.to_string()),
            thread("lead2", "lead2-root"),
        ])
        .unwrap();
    handle
        .upsert_run_context(&storage::RunContextRecord {
            run_id: "lead2-root".into(),
            role: "Orchestrator".into(),
            name: "chat:Orchestrator:lead2".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: true,
            updated_at_ns: 10,
            host_inputs_json: "[]".into(),
        })
        .unwrap();
    handle
        .apply_lane_move_transition(
            ledger::LaneManagementRequest {
                operation_id: "move".into(),
                lane_id: lane.lane_id.clone(),
                expected_management_revision: 1,
                action: ledger::LaneManagementAction::Move {
                    lead_thread_id: "lead2".into(),
                    expected_lead_root_run_id: "lead2-root".into(),
                    confirmed_live_lead: None,
                },
            },
            ledger::LaneManagementActor::User,
            None,
            ledger::LaneMoveFence {
                old_lead_thread_id: "lead".into(),
                old_lead_root_run_id: Some(f.lead.to_string()),
                lead_live: false,
            },
            11,
        )
        .unwrap();
}

// Given: readable notices, then one damaged notice
// When: the lead lists the problems twice in each state
// Then: nothing is listed without a problem, and an unchanged state keeps its revision
#[tokio::test(flavor = "multi_thread")]
async fn h3_an_unchanged_listing_keeps_its_revision_and_a_clean_one_is_empty() {
    let f = Fixture::with_manual_delivery().await;
    let lanes = f.noticed_lanes(2);
    let clean = f.record_page("lead", page_request(32, None)).unwrap();
    assert!(clean.items.is_empty());
    assert_eq!(clean.next_cursor, None);

    f.damage_notice(&f.notice_of(&lanes[1]), "payload=X'00'");
    let first = f.record_page("lead", page_request(32, None)).unwrap();
    let again = f.record_page("lead", page_request(32, None)).unwrap();
    assert_eq!(first, again);
    assert_ne!(first.snapshot_revision, clean.snapshot_revision);
}

// Given: notices whose kind or lane id is not safe to show
// When: the lead lists the problems
// Then: each is still an item without the value, which reaches no reply, cursor or log
#[tokio::test(flavor = "multi_thread")]
async fn h4_an_unsafe_value_is_counted_but_never_shown_or_logged() {
    let f = Fixture::with_manual_delivery().await;
    let token = format!("gh{}_{}", "p", "z".repeat(36));
    let lanes = f.noticed_lanes(3);
    for (lane, kind) in [(&lanes[0], token.as_str()), (&lanes[1], "two\nwordsxyz")] {
        f.sql()
            .execute(
                "UPDATE lane_notifications SET event_kind=?2 WHERE notification_id=?1",
                rusqlite::params![f.notice_of(lane), kind],
            )
            .unwrap();
    }
    f.damage_notice(
        &f.notice_of(&lanes[2]),
        "event_kind=CAST(X'71717171717171FF' AS TEXT)",
    );
    // Storage may name a lane id of up to 256 bytes; the wire id holds 128.
    let long = f.ledger_lane(&"w".repeat(200), 3);
    f.report_with_notice(&long, "ready", "done");
    f.damage_notice(&f.notice_of(&long), "payload=X'00'");

    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let first = f.record_page("lead", page_request(3, None)).unwrap();
    let second = f
        .record_page("lead", page_request(3, first.next_cursor.clone()))
        .unwrap();

    let items = [first.items.clone(), second.items.clone()].concat();
    assert_eq!(items.len(), 4);
    assert!(items[..3].iter().all(|item| notice(item).kind.is_none()));
    assert_eq!(items[3].lane_id, None);
    assert_eq!(notice(&items[3]).kind.as_deref(), Some("ready"));
    let seen = format!(
        "{}{}{:?}{}",
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap(),
        first.next_cursor,
        logs.text()
    );
    assert!(seen.contains("lane records listed"), "{seen}");
    for raw in [token.as_str(), "wordsxyz", "qqqqqqq", &"w".repeat(200)] {
        assert!(!seen.contains(raw), "{raw}");
    }
}

// Given: an instruction withdrawn by a close and then damaged, and a deleted lead's oldest
//        instruction of an unknown kind
// When: the lead and the lane's thread list the problems
// Then: the wire carries what storage found
#[tokio::test(flavor = "multi_thread")]
async fn h5_a_withdrawn_instruction_and_a_deleted_senders_instruction_reach_the_wire() {
    let f = Fixture::with_manual_delivery().await;
    let lane = f.started_ledger_lane();
    let id = f.instruct(&lane, "s1");
    let handle = f.storage.handle();
    let context = handle.lane_close_context(lane.lane_id.clone()).unwrap();
    handle
        .close_lane(CloseLane {
            closer: LaneCloser::Human {
                surface: "web".into(),
                client_id: Some("client-1".into()),
            },
            kind: LaneCloseKind::HumanClosed,
            lane_id: lane.lane_id.clone(),
            ready_seq: None,
            expected_management_revision: context.management_revision,
            expected_request_revision: context.request_revision,
            note: "ending this lane".into(),
            verification_id: None,
            at_ns: 30,
        })
        .unwrap();
    f.damage_notice(&id, "payload=X'00'");
    let listed = f.record_page("lead", page_request(32, None)).unwrap();
    assert_eq!(lane_ids(&listed), ["lane-00"]);
    assert_eq!(
        notice(&listed.items[0]),
        &LaneNoticeIssue {
            kind: Some("instruction".into()),
            instruction_seq: Some(Sequence(1)),
            reason: LaneNoticeProblem::Unreadable,
            state: LaneNoticeState::Withdrawn,
            receipt: LaneNoticeReceipt::NotReceived,
            holds_back_instructions: false,
        }
    );

    let f = Fixture::with_manual_delivery().await;
    let lane = f.started_ledger_lane();
    let id = f.instruct(&lane, "s1");
    f.instruct(&lane, "s2");
    f.damage_notice(&id, "event_kind='future_kind'");
    // No public call writes a tombstone alone; retention reclaims a whole thread family.
    f.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('lead','lead',50)",
            [],
        )
        .unwrap();
    let listed = f
        .record_page(&lane.thread_id, page_request(32, None))
        .unwrap();
    assert_eq!(listed.items.len(), 1);
    assert_eq!(
        notice(&listed.items[0]),
        &LaneNoticeIssue {
            kind: Some("future_kind".into()),
            instruction_seq: Some(Sequence(1)),
            reason: LaneNoticeProblem::UnknownKind,
            state: LaneNoticeState::Pending,
            receipt: LaneNoticeReceipt::NotReceived,
            // The tombstone fence keeps the row as it is and delivery passes over it.
            holds_back_instructions: false,
        }
    );
}

// Given: another lane's damaged notice, and a damaged instruction withdrawn as its lane claims
//        it while the lead's notice cannot be written
// When: the lead lists the problems a page at a time, and again after another such withdrawal
// Then: the record follows the notice issues, the old cursor goes stale, and the wire names
//       the cause and that the lead was not told
#[tokio::test(flavor = "multi_thread")]
async fn withdrawal_records_follow_the_notice_issues_in_one_listing() {
    use storage::lane_delivery::{
        LaneClaimRequest, LaneClaimResult, LaneDeliveryOwner, LaneDestinationAction,
    };

    let f = Fixture::with_manual_delivery().await;
    let lane = f.started_ledger_lane();
    let other = f.ledger_lane("lane-01", 1);
    f.report_with_notice(&other, "ready", "done");
    let handle = f.storage.handle();
    handle
        .execute_batch_for_test(
            "UPDATE lane_notifications SET payload=X'00' WHERE lane_id='lane-01';
             CREATE TRIGGER fail_notice BEFORE INSERT ON lane_notifications WHEN NEW.event_kind='instructions_withdrawn' BEGIN SELECT RAISE(ABORT,'injected'); END;",
        )
        .unwrap();
    let owner = LaneDeliveryOwner {
        root_run_id: lane.run.clone(),
        generation: 1,
    };
    handle
        .bind_lane_delivery_destination(
            lane.thread_id.clone(),
            0,
            owner.clone(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    let withdraw_at_delivery = |operation: &str, now: i64| {
        let id = f.instruct(&lane, operation);
        handle
            .execute_batch_for_test(&format!(
                "UPDATE lane_notifications SET payload=X'00' WHERE notification_id='{id}'"
            ))
            .unwrap();
        let claimed = handle
            .claim_lane_deliveries(LaneClaimRequest {
                destination_thread_id: lane.thread_id.clone(),
                expected_destination_epoch: 1,
                owner: owner.clone(),
                token: operation.into(),
                now_ns: now,
                lease_until_ns: now + 100,
                allow_non_waking: false,
            })
            .unwrap();
        assert_eq!(claimed, LaneClaimResult::Empty);
    };
    withdraw_at_delivery("s1", 5_000_000);

    let first = f.record_page("lead", page_request(2, None)).unwrap();
    assert!(
        first
            .items
            .iter()
            .all(|item| matches!(item.issue, LaneRecordIssueKind::Notice(_)))
    );
    let second = f
        .record_page("lead", page_request(2, first.next_cursor.clone()))
        .unwrap();
    assert_eq!(second.next_cursor, None);
    assert_eq!(second.snapshot_revision, first.snapshot_revision);
    assert_eq!(
        serde_json::to_value(&second.items).unwrap(),
        serde_json::json!([{
            "lane_id": "lane-00",
            "issue": {
                "type": "instructions_withdrawn",
                "payload": {
                    "withdrawn_instructions": 1,
                    "cause": "update_earlier_management",
                    "change_revision": "1",
                    "recorded_at": "5",
                    "notice": {
                        "type": "unreachable",
                        "payload": {"reason": "the notice could not be written"}
                    }
                }
            }
        }])
    );

    withdraw_at_delivery("s2", 6_000_000);
    let stale = f
        .record_page("lead", page_request(2, first.next_cursor))
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::Conflict);
}
