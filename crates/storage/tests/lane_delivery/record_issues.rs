//! The read-only list of lane notices that the current checks find a problem with. Rows are
//! written by the product's own paths (reports, instructions, answers, claims, accepts, closes
//! and moves); SQL is used only to damage them.
use super::*;
use storage::lane_instructions::*;
use storage::lane_management::*;

const LANE_THREAD: &str = "thread-1";

fn issues(f: &Fixture, thread: &str) -> Vec<LaneRecordIssueRow> {
    let db = f.db();
    db.read_snapshot(|db| db.lane_record_issues(thread))
        .unwrap()
}
fn problems(rows: &[LaneRecordIssueRow]) -> Vec<(&str, LaneNoticeProblem)> {
    rows.iter()
        .map(|row| (row.lane_id.as_deref().unwrap_or("-"), row.problem))
        .collect()
}
fn ready(f: &Fixture, n: u32) {
    f.lane(n, LanePolicy::Attached);
    f.h()
        .append_lane_report_with_delivery(
            format!("lane-{n}"),
            1,
            report(LaneStatus::Ready),
            i64::from(n) + 1,
        )
        .unwrap();
}
fn row_id(f: &Fixture, lane: u32, kind: &str) -> String {
    f.sql()
        .query_row(
            "SELECT notification_id FROM lane_notifications WHERE lane_id=?1 AND event_kind=?2",
            rusqlite::params![format!("lane-{lane}"), kind],
            |r| r.get(0),
        )
        .unwrap()
}
/// Fault injection: sets columns of one stored notice.
fn damage(f: &Fixture, id: &str, assignment: &str) {
    let changed = f
        .sql()
        .execute(
            &format!("UPDATE lane_notifications SET {assignment} WHERE notification_id=?1"),
            [id],
        )
        .unwrap();
    assert_eq!(changed, 1, "{assignment}");
}
/// Fault injection: rewrites the payload as the writer would have encoded the changed notice,
/// so that only the changed field differs.
fn rewrite(f: &Fixture, id: &str, change: impl FnOnce(&mut LaneNotification)) {
    let payload: String = f
        .sql()
        .query_row(
            "SELECT payload FROM lane_notifications WHERE notification_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    let mut notice: LaneNotification = serde_json::from_str(&payload).unwrap();
    change(&mut notice);
    let changed = f
        .sql()
        .execute(
            "UPDATE lane_notifications SET payload=?2 WHERE notification_id=?1",
            rusqlite::params![id, serde_json::to_string(&notice).unwrap()],
        )
        .unwrap();
    assert_eq!(changed, 1);
}
/// Fault injection: no public call writes a tombstone alone (retention confirms and reclaims a
/// whole thread family), so the row is inserted as the other lane tests do.
fn tombstone(f: &Fixture, thread: &str) {
    f.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES (?1,?1,50)",
            [thread],
        )
        .unwrap();
}
/// A started lane 1 whose lead has the saved root context an instruction requires.
fn open(f: &Fixture) -> LaneDeliveryOwner {
    let owner = started(f);
    f.h().upsert_run_context(&snapshot().record).unwrap();
    owner
}
fn supplement(f: &Fixture, operation: &str) -> String {
    f.h()
        .apply_lane_instruction(
            LaneInstructionRequest {
                operation_id: operation.into(),
                lane_id: "lane-1".into(),
                expected_management_revision: 1,
                expected_brief_revision: 1,
                action: LaneInstructionAction::Supplement {
                    message: operation.into(),
                },
            },
            LaneInstructionActor {
                thread_id: "lead".into(),
                root_run_id: "lead-root".into(),
            },
            4,
        )
        .unwrap()
        .notification_id
        .unwrap()
}
/// The lane's question answered by its lead: a notice from the lead to the lane's thread.
fn answered(f: &Fixture) -> String {
    f.create(1, 0, LaneDeliveryBinding::Bound);
    f.h()
        .mutate_lane_question(mutation(
            0,
            LaneQuestionAction::Answer {
                text: "proceed".into(),
                origin: AnswerOrigin::LaneLead {
                    run_id: "lead-root".into(),
                    thread_id: "lead".into(),
                },
            },
        ))
        .unwrap();
    row_id(f, 1, "answer")
}
fn accept(f: &Fixture) -> LaneDeliveryClaim {
    let claimed = claim(&f.h(), 100);
    f.h()
        .accept_lane_delivery(claimed.clone(), snapshot(), 101)
        .unwrap()
        .unwrap();
    claimed
}
fn move_to_lead2(f: &Fixture) {
    let thread = |id: &str, root: &str| storage::threads::ThreadUpsert {
        thread_id: id.into(),
        root_run_id: Some(root.into()),
        chat_role: Some("Orchestrator".into()),
        project_id: Some("project".into()),
        ..Default::default()
    };
    f.h()
        .upsert_threads_host(&[
            thread(LANE_THREAD, "run-1"),
            thread("lead", "lead-root"),
            thread("lead2", "lead2-root"),
        ])
        .unwrap();
    let mut root = snapshot().record;
    root.run_id = "lead2-root".into();
    root.name = "chat:Orchestrator:lead2".into();
    f.h().upsert_run_context(&root).unwrap();
    f.h()
        .apply_lane_move_transition(
            LaneManagementRequest {
                operation_id: "move".into(),
                lane_id: "lane-1".into(),
                expected_management_revision: 1,
                action: LaneManagementAction::Move {
                    lead_thread_id: "lead2".into(),
                    expected_lead_root_run_id: "lead2-root".into(),
                    confirmed_live_lead: None,
                },
            },
            LaneManagementActor::User,
            None,
            LaneMoveFence {
                old_lead_thread_id: "lead".into(),
                old_lead_root_run_id: Some("lead-root".into()),
                lead_live: false,
            },
            11,
        )
        .unwrap();
}

// Given: a readable Ready notice beside one damaged notice
// When: the lead lists the problems
// Then: exactly one item names the damage, and the readable Ready is never listed
#[test]
fn s1_each_damaged_report_notice_is_one_item() {
    use LaneNoticeProblem::{Mismatch, UnknownKind, Unreadable};
    type Damage = fn(&Fixture, &str);
    let cases: [(&str, Damage, LaneNoticeProblem, Option<&str>); 13] = [
        (
            "blob payload",
            |f, id| damage(f, id, "payload=X'00'"),
            Unreadable,
            Some("ready"),
        ),
        (
            "payload that is not utf-8",
            |f, id| damage(f, id, "payload=CAST(X'FF' AS TEXT)"),
            Unreadable,
            Some("ready"),
        ),
        (
            "payload that is not json",
            |f, id| damage(f, id, "payload='not json'"),
            Unreadable,
            Some("ready"),
        ),
        (
            "json of an unknown shape",
            |f, id| damage(f, id, r#"payload='{"hello":1}'"#),
            Unreadable,
            Some("ready"),
        ),
        (
            "a kind this build does not know",
            |f, id| damage(f, id, "event_kind='future_kind'"),
            UnknownKind,
            Some("future_kind"),
        ),
        (
            "a failed row with a ready payload",
            |f, id| damage(f, id, "event_kind='failed'"),
            Mismatch,
            Some("failed"),
        ),
        (
            "a failed notice whose kind has no semantic key",
            |f, id| {
                damage(f, id, "event_kind='failed'");
                rewrite(f, id, |notice| {
                    notice.kind = LaneNotificationKind::Failed {
                        episode: String::new(),
                        revision: None,
                    }
                });
            },
            Mismatch,
            Some("failed"),
        ),
        (
            "another id in the payload",
            |f, id| rewrite(f, id, |notice| notice.notification_id = "ln-other".into()),
            Mismatch,
            Some("ready"),
        ),
        (
            "another destination in the payload",
            |f, id| {
                rewrite(f, id, |notice| {
                    notice.destination_thread_id = "elsewhere".into()
                })
            },
            Mismatch,
            Some("ready"),
        ),
        (
            "another revision in the payload",
            |f, id| rewrite(f, id, |notice| notice.management_revision = 7),
            Mismatch,
            Some("ready"),
        ),
        (
            "another sender in the payload",
            |f, id| rewrite(f, id, |notice| notice.source_thread_id = "elsewhere".into()),
            Mismatch,
            Some("ready"),
        ),
        (
            "a field this build does not write back",
            |f, id| damage(f, id, "payload=json_set(payload,'$.added',1)"),
            Mismatch,
            Some("ready"),
        ),
        (
            "a blob event kind",
            |f, id| damage(f, id, "event_kind=X'00'"),
            Unreadable,
            None,
        ),
    ];
    for (case, apply, problem, kind) in cases {
        let f = Fixture::new();
        ready(&f, 1);
        ready(&f, 2);
        assert!(issues(&f, "lead").is_empty(), "{case}");
        apply(&f, &row_id(&f, 1, "ready"));

        assert_eq!(
            issues(&f, "lead"),
            vec![LaneRecordIssueRow {
                lane_id: Some("lane-1".into()),
                kind: kind.map(str::to_owned),
                instruction_seq: None,
                problem,
                state: LaneNoticeState::Pending,
                receipt: LaneNoticeReceipt::NotReceived,
                holds_back_instructions: false,
            }],
            "{case}"
        );
    }
}

// Given: a queued instruction whose row no longer matches its ledger entry
// When: the lead lists the problems
// Then: the ledger comparison alone makes it a mismatch, and a readable Ready is not listed
#[test]
fn s1_an_instruction_must_match_its_ledger_entry() {
    type Damage = fn(&Fixture, &str);
    let cases: [(&str, Damage); 3] = [
        ("another sequence number", |f, id| {
            rewrite(f, id, |notice| {
                notice.kind = LaneNotificationKind::Instruction { instruction_seq: 9 }
            })
        }),
        ("addressed to another thread", |f, id| {
            damage(f, id, "destination_thread_id='thread-2'");
            rewrite(f, id, |notice| {
                notice.destination_thread_id = "thread-2".into()
            });
        }),
        ("a ledger entry under a ready notice", |f, id| {
            damage(f, id, "event_kind='ready'");
            rewrite(f, id, |notice| {
                notice.kind = LaneNotificationKind::Ready {
                    revision: None,
                    request_revision: 1,
                }
            });
        }),
    ];
    for (case, apply) in cases {
        let f = Fixture::new();
        open(&f);
        ready(&f, 2);
        let id = supplement(&f, "s1");
        assert!(issues(&f, "lead").is_empty(), "{case}");
        apply(&f, &id);

        let listed = issues(&f, "lead");
        assert_eq!(
            problems(&listed),
            [("lane-1", LaneNoticeProblem::Mismatch)],
            "{case}"
        );
        assert_eq!(listed[0].instruction_seq, Some(1), "{case}");
    }
}

// Given: readable pending notices with and without a receipt that proves them
// When: the lead lists the problems
// Then: only the ones whose receipt cannot be proven or whose receipt ID is taken are listed
#[test]
fn s2_receipts_are_proven_or_listed() {
    use LaneNoticeProblem::{ReceiptConflict, ReceiptUnproven, Unreadable};
    let f = Fixture::new();
    ready(&f, 1);
    accept(&f);
    assert!(issues(&f, "lead").is_empty(), "a proven receipt");
    damage(&f, &row_id(&f, 1, "ready"), "payload=X'00'");
    let listed = issues(&f, "lead");
    assert_eq!(problems(&listed), [("lane-1", Unreadable)]);
    assert_eq!(listed[0].receipt, LaneNoticeReceipt::Received);

    let f = Fixture::new();
    ready(&f, 1);
    damage(
        &f,
        &row_id(&f, 1, "ready"),
        "receipt_prompt_id='lane-notification:other'",
    );
    let listed = issues(&f, "lead");
    assert_eq!(problems(&listed), [("lane-1", ReceiptUnproven)]);
    assert_eq!(listed[0].receipt, LaneNoticeReceipt::ReceivedUnproven);

    let f = Fixture::new();
    ready(&f, 1);
    ready(&f, 2);
    let (a, b) = (row_id(&f, 1, "ready"), row_id(&f, 2, "ready"));
    damage(
        &f,
        &a,
        &format!("receipt_prompt_id='lane-notification:{b}'"),
    );
    let listed = issues(&f, "lead");
    assert_eq!(
        problems(&listed),
        [("lane-1", ReceiptUnproven), ("lane-2", ReceiptConflict)]
    );
    assert_eq!(listed[1].receipt, LaneNoticeReceipt::NotReceived);
}

// Given: a pending and an acknowledged readable notice
// When: the lane's management revision moves past them
// Then: only the pending one is listed, as stale
#[test]
fn s3_a_pending_notice_of_an_earlier_revision_is_stale() {
    let f = Fixture::new();
    ready(&f, 1);
    ready(&f, 2);
    let claimed = accept(&f);
    f.h().ack_lane_delivery(claimed, 102).unwrap();
    ready(&f, 3);
    let bumped = f
        .sql()
        .execute(
            "UPDATE lanes SET management_revision=management_revision+1",
            [],
        )
        .unwrap();
    assert_eq!(bumped, 3);

    assert_eq!(
        problems(&issues(&f, "lead")),
        [("lane-3", LaneNoticeProblem::StaleRevision)]
    );
}

// Given: notices that were acknowledged, set aside by a claim, withdrawn by a close and
//        retired by a move, each unreadable
// When: their lead lists the problems
// Then: every state is listed
#[test]
fn s4_every_state_of_an_unreadable_notice_is_listed() {
    let only = |f: &Fixture| {
        let listed = issues(f, "lead");
        assert_eq!(
            problems(&listed),
            [("lane-1", LaneNoticeProblem::Unreadable)]
        );
        (listed[0].state, listed[0].receipt)
    };

    let f = Fixture::new();
    ready(&f, 1);
    let claimed = accept(&f);
    f.h().ack_lane_delivery(claimed, 102).unwrap();
    damage(&f, &row_id(&f, 1, "ready"), "payload=X'00'");
    assert_eq!(
        only(&f),
        (LaneNoticeState::Acknowledged, LaneNoticeReceipt::Received)
    );

    let f = Fixture::new();
    ready(&f, 1);
    damage(&f, &row_id(&f, 1, "ready"), "payload='not json'");
    assert_eq!(
        f.h().claim_lane_deliveries(request(100)).unwrap(),
        LaneClaimResult::Empty
    );
    assert_eq!(
        only(&f),
        (LaneNoticeState::Retired, LaneNoticeReceipt::NotReceived)
    );

    let f = Fixture::new();
    open(&f);
    let id = supplement(&f, "s1");
    f.h()
        .close_lane(human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    damage(&f, &id, "payload=X'00'");
    assert_eq!(
        only(&f),
        (LaneNoticeState::Withdrawn, LaneNoticeReceipt::NotReceived)
    );

    let f = Fixture::new();
    open(&f);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let id = row_id(&f, 1, "ready");
    move_to_lead2(&f);
    damage(&f, &id, "payload=X'00'");
    assert_eq!(
        only(&f),
        (LaneNoticeState::Retired, LaneNoticeReceipt::NotReceived)
    );
}

// Given: the oldest pending instruction of a deleted lead, of a kind this build does not know
// When: the lane's thread lists the problems
// Then: it is listed as holding back the next one, which is not listed itself
#[test]
fn s5_a_deleted_senders_oldest_instruction_is_listed() {
    let f = Fixture::new();
    open(&f);
    let first = supplement(&f, "s1");
    supplement(&f, "s2");
    // Before the tombstone: the row's update trigger refuses it afterwards.
    damage(&f, &first, "event_kind='future_kind'");
    tombstone(&f, "lead");

    assert_eq!(
        issues(&f, LANE_THREAD),
        vec![LaneRecordIssueRow {
            lane_id: Some("lane-1".into()),
            kind: Some("future_kind".into()),
            instruction_seq: Some(1),
            problem: LaneNoticeProblem::UnknownKind,
            state: LaneNoticeState::Pending,
            receipt: LaneNoticeReceipt::NotReceived,
            holds_back_instructions: true,
        }]
    );
}

// Given: a deleted lead's answer, once with an unreadable payload and once of an unknown kind
//        that no ledger holds
// When: the lane's thread lists the problems
// Then: the answer is listed, as the claim still considers it; the unknown kind is not
#[test]
fn s5_a_deleted_senders_other_notices_follow_the_claim() {
    let f = Fixture::new();
    open(&f);
    let id = answered(&f);
    damage(&f, &id, "payload='not json'");
    tombstone(&f, "lead");
    let listed = issues(&f, LANE_THREAD);
    assert_eq!(
        problems(&listed),
        [("lane-1", LaneNoticeProblem::Unreadable)]
    );
    assert_eq!(listed[0].kind.as_deref(), Some("answer"));

    let f = Fixture::new();
    open(&f);
    let id = answered(&f);
    damage(&f, &id, "event_kind='future_kind'");
    assert_eq!(
        problems(&issues(&f, LANE_THREAD)),
        [("lane-1", LaneNoticeProblem::UnknownKind)]
    );
    tombstone(&f, "lead");
    assert!(issues(&f, LANE_THREAD).is_empty());
}

// Given: damaged notices of a lane
// When: its lead, its thread, an unrelated thread and, after a move, its old lead list them
// Then: lead and lane see the same rows, and the old lead only those addressed to it; a
//       deleted destination or lane thread hides them
#[test]
fn s5_the_list_covers_the_thread_and_the_lanes_it_leads_or_is() {
    let f = Fixture::new();
    open(&f);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    damage(&f, &row_id(&f, 1, "ready"), "payload=X'00'");
    damage(&f, &supplement(&f, "s1"), "payload=X'00'");
    let both = issues(&f, "lead");
    assert_eq!(both.len(), 2);
    assert_eq!(issues(&f, LANE_THREAD), both);
    assert!(issues(&f, "unrelated").is_empty());

    let f = Fixture::new();
    open(&f);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let (report_id, instruction_id) = (row_id(&f, 1, "ready"), supplement(&f, "s1"));
    move_to_lead2(&f);
    damage(&f, &report_id, "payload=X'00'");
    damage(&f, &instruction_id, "payload=X'00'");
    let kinds = |thread: &str| {
        issues(&f, thread)
            .into_iter()
            .map(|row| row.kind.unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds("lead"), ["ready"]);
    assert_eq!(kinds("lead2"), ["ready", "instruction"]);
    assert_eq!(kinds(LANE_THREAD), ["ready", "instruction"]);

    // The report is addressed to `lead`: deleting it hides that row only.
    tombstone(&f, "lead");
    assert_eq!(kinds(LANE_THREAD), ["instruction"]);
    tombstone(&f, LANE_THREAD);
    assert!(kinds("lead2").is_empty());
}

// Given: two queued instructions
// When: one of them has a problem
// Then: only the oldest pending one with another behind it is marked as holding back
#[test]
fn s6_only_the_oldest_pending_instruction_holds_back() {
    let held = |f: &Fixture| {
        issues(f, "lead")
            .into_iter()
            .map(|row| (row.instruction_seq.unwrap(), row.holds_back_instructions))
            .collect::<Vec<_>>()
    };
    let two = || {
        let f = Fixture::new();
        open(&f);
        let ids = (supplement(&f, "s1"), supplement(&f, "s2"));
        (f, ids)
    };

    let (f, (first, _)) = two();
    damage(&f, &first, "payload=X'00'");
    assert_eq!(held(&f), [(1, true)]);

    let f = Fixture::new();
    open(&f);
    damage(&f, &supplement(&f, "s1"), "payload=X'00'");
    assert_eq!(held(&f), [(1, false)]);

    let (f, (_, second)) = two();
    damage(&f, &second, "payload=X'00'");
    assert_eq!(held(&f), [(2, false)]);

    // The claim's predicate is "pending": a receipt ID does not move the head on.
    let (f, (first, _)) = two();
    damage(&f, &first, "receipt_prompt_id='lane-notification:other'");
    assert_eq!(held(&f), [(1, true)]);
}

fn stored_rows(f: &Fixture) -> Vec<Vec<rusqlite::types::Value>> {
    let sql = f.sql();
    ["lane_notifications", "host_input_receipts"]
        .iter()
        .flat_map(|table| {
            let mut statement = sql
                .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
                .unwrap();
            let columns = statement.column_count();
            statement
                .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
                .unwrap()
                .collect::<Result<Vec<Vec<_>>, _>>()
                .unwrap()
        })
        .collect()
}

// Given: a notice of an unknown kind while the lead is completed, wakes are suppressed, the
//        destination is stopped or its lease is held
// When: the lead lists the problems
// Then: each lists it alike, and listing changes no stored row
#[test]
fn s7_listing_depends_on_no_delivery_state_and_writes_nothing() {
    type State = fn(&Fixture);
    let states: [(&str, State); 5] = [
        ("nothing", |_| {}),
        ("a completed root", |f| {
            let mut record = snapshot().record;
            record.terminal_phase = "Done".into();
            f.h().upsert_run_context(&record).unwrap();
        }),
        ("suppressed wakes", |f| {
            f.sql()
                .execute(
                    r#"UPDATE lanes SET wake_guard_json='{"suppressed":true}'"#,
                    [],
                )
                .unwrap();
        }),
        ("a stopped destination", |f| {
            f.h()
                .bind_lane_delivery_destination(
                    "lead".into(),
                    0,
                    owner(),
                    LaneDestinationAction::Stop,
                )
                .unwrap();
        }),
        ("a held lease", |f| {
            claim(&f.h(), 100);
        }),
    ];
    for (case, enter) in states {
        let f = Fixture::new();
        ready(&f, 1);
        ready(&f, 2);
        enter(&f);
        damage(&f, &row_id(&f, 1, "ready"), "event_kind='future_kind'");
        let before = stored_rows(&f);

        assert_eq!(
            problems(&issues(&f, "lead")),
            [("lane-1", LaneNoticeProblem::UnknownKind)],
            "{case}"
        );
        assert_eq!(stored_rows(&f), before, "{case}");
    }
}

// Given: event kinds that are token-shaped, multi-line, too long or not lowercase
// When: the notice is listed
// Then: it is still one item, without the kind
#[test]
fn s8_an_unsafe_kind_is_listed_without_it() {
    let token = format!("gh{}_{}", "p", "z".repeat(36));
    for kind in [token.as_str(), "two\nlines", &"k".repeat(65), "Future"] {
        let f = Fixture::new();
        ready(&f, 1);
        let id = row_id(&f, 1, "ready");
        f.sql()
            .execute(
                "UPDATE lane_notifications SET event_kind=?2 WHERE notification_id=?1",
                rusqlite::params![id, kind],
            )
            .unwrap();

        let listed = issues(&f, "lead");
        assert_eq!(
            problems(&listed),
            [("lane-1", LaneNoticeProblem::UnknownKind)],
            "{kind:?}"
        );
        assert_eq!(listed[0].kind, None, "{kind:?}");
    }
}
