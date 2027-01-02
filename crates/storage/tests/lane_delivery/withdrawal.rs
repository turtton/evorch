//! ADR 0044 §5: an explicit close withdraws the lane's undelivered instructions. These run the
//! production writer: what the close leaves of a claim, what its record says to a reader, and
//! which brief revision a later report is bound to.
use super::*;
use storage::lane_instructions::*;

const LANE_THREAD: &str = "thread-1";

/// The claim of lane `n`'s bound thread.
fn of_lane(n: u32, now: i64) -> LaneClaimRequest {
    thread_request(n, 1, now)
}
fn delivery_of(f: &Fixture, n: u32, seq: u64) -> LaneInstructionDelivery {
    f.h()
        .lane_instruction_delivery(&format!("lane-{n}"), seq)
        .unwrap()
        .unwrap()
}
fn claimed(f: &Fixture, request: LaneClaimRequest) -> LaneDeliveryClaim {
    match f.h().claim_lane_deliveries(request).unwrap() {
        LaneClaimResult::Claimed(claim) => claim,
        other => panic!("expected claim: {other:?}"),
    }
}

/// A started lane whose lead has the saved root context an instruction requires.
fn open(f: &Fixture) -> LaneDeliveryOwner {
    let owner = started(f);
    f.h().upsert_run_context(&snapshot().record).unwrap();
    owner
}

fn brief_of(objective: &str) -> LaneBrief {
    LaneBrief {
        verification_requirements: Default::default(),
        objective: objective.into(),
        inputs: vec![],
        deliverables: vec![],
        acceptance_criteria: vec!["verified".into()],
        constraints: vec![],
        workspace: Default::default(),
        report_policy: LanePolicy::Attached,
    }
}
fn send(
    f: &Fixture,
    operation: &str,
    brief_revision: u64,
    action: LaneInstructionAction,
) -> LaneInstructionResult {
    f.h()
        .apply_lane_instruction(
            LaneInstructionRequest {
                operation_id: operation.into(),
                lane_id: "lane-1".into(),
                expected_management_revision: 1,
                expected_brief_revision: brief_revision,
                action,
            },
            LaneInstructionActor {
                thread_id: "lead".into(),
                root_run_id: "lead-root".into(),
            },
            4,
        )
        .unwrap()
}
fn supplement(f: &Fixture, operation: &str, brief_revision: u64) -> LaneInstructionResult {
    send(
        f,
        operation,
        brief_revision,
        LaneInstructionAction::Supplement {
            message: operation.into(),
        },
    )
}
fn revise(f: &Fixture, operation: &str, brief_revision: u64) -> LaneInstructionResult {
    send(
        f,
        operation,
        brief_revision,
        LaneInstructionAction::ReviseBrief {
            brief: brief_of(operation),
        },
    )
}
fn delivery(f: &Fixture, seq: u64) -> LaneInstructionDelivery {
    f.h()
        .lane_instruction_delivery("lane-1", seq)
        .unwrap()
        .unwrap()
}
/// The lane side's claim of its own thread.
fn lane_request(owner: &LaneDeliveryOwner, now: i64) -> LaneClaimRequest {
    LaneClaimRequest {
        destination_thread_id: LANE_THREAD.into(),
        expected_destination_epoch: 1,
        owner: owner.clone(),
        token: format!("lane-claim-{now}"),
        now_ns: now,
        lease_until_ns: now + 100,
        allow_non_waking: false,
    }
}
fn lane_claim(f: &Fixture, owner: &LaneDeliveryOwner, now: i64) -> LaneDeliveryClaim {
    match f
        .h()
        .claim_lane_deliveries(lane_request(owner, now))
        .unwrap()
    {
        LaneClaimResult::Claimed(claim) => claim,
        other => panic!("expected claim: {other:?}"),
    }
}
/// Commits the lane's conversation snapshot and the receipts of `claim`, without the ACK.
fn receive(f: &Fixture, claim: &LaneDeliveryClaim, expected: Option<u64>, now: i64) -> u64 {
    let mut write = snapshot();
    write.record.run_id = "run-1".into();
    write.record.updated_at_ns = now;
    if expected.is_none() {
        f.h().upsert_run_context(&write.record).unwrap();
    }
    write.expected_snapshot_revision = expected;
    f.h()
        .accept_lane_delivery(claim.clone(), write, now)
        .unwrap()
        .unwrap()
        .snapshot_revision
}
fn close_by_person(f: &Fixture) -> LaneCloseResult {
    f.h()
        .close_lane(human_close(f, LaneCloseKind::HumanClosed))
        .unwrap()
}
fn notices(f: &Fixture) -> Vec<(String, String, String)> {
    let sql = f.sql();
    let mut statement = sql
        .prepare(
            "SELECT event_kind,state,payload FROM lane_notifications WHERE destination_thread_id='thread-1' ORDER BY notification_id",
        )
        .unwrap();
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

// Given: a received but unacknowledged instruction, a pending answer and two queued
//        instructions
// When: a person closes the lane
// Then: the close withdraws and counts exactly the two; the received one and the answer keep
//       their state, and no stored payload changes
#[test]
fn a_close_withdraws_only_the_queued_instructions() {
    let f = Fixture::new();
    let owner = open(&f);
    supplement(&f, "s1", 1);
    let claim = lane_claim(&f, &owner, 10);
    receive(&f, &claim, None, 11);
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
    supplement(&f, "s2", 1);
    supplement(&f, "s3", 1);
    let before = notices(&f);

    let closed = close_by_person(&f);

    assert_eq!(closed.withdrawn_instructions, Some(2));
    assert_eq!(delivery(&f, 1), LaneInstructionDelivery::Delivered);
    assert_eq!(delivery(&f, 2), LaneInstructionDelivery::Withdrawn);
    assert_eq!(delivery(&f, 3), LaneInstructionDelivery::Withdrawn);
    assert_eq!(
        f.h().lane_oldest_queued_instruction("lane-1").unwrap(),
        None
    );
    let after = notices(&f);
    assert_eq!(before.len(), after.len());
    let mut withdrawn = 0;
    for ((kind, state, payload), (_, state_after, payload_after)) in before.iter().zip(&after) {
        assert_eq!(payload, payload_after);
        if state != state_after {
            assert_eq!(
                (kind.as_str(), state_after.as_str()),
                ("instruction", "obsolete")
            );
            withdrawn += 1;
        }
    }
    assert_eq!(withdrawn, 2);
    assert!(after.iter().any(|n| n.0 == "answer" && n.1 == "pending"));
}

// Given: seven lanes whose oldest instruction is unreadable, unknown or does not match, each in
//        another way, with a readable one behind it
// When: their lead and then the lanes' threads claim
// Then: only the lane's thread withdraws the oldest and claims the next
#[test]
fn an_unreadable_oldest_instruction_is_withdrawn_and_the_next_is_claimed() {
    type Damage = fn(&Fixture, &str);
    let cases: [Damage; 7] = [
        |f, id| damage(f, id, "payload='not json'"),
        |f, id| damage(f, id, "event_kind='future_kind'"),
        |f, id| damage(f, id, "destination_thread_id=X'00'"),
        |f, id| {
            damage(f, id, "destination_thread_id='lead'");
            rewrite(f, id, |notice| notice.destination_thread_id = "lead".into());
        },
        |f, id| damage(f, id, "management_revision=2"),
        |f, id| {
            rewrite(f, id, |notice| {
                notice.kind = LaneNotificationKind::Instruction { instruction_seq: 9 }
            })
        },
        |f, id| damage(f, id, "lane_id='lane-8'"),
    ];
    let f = Fixture::new();
    open(&f);
    f.lane(8, LanePolicy::Attached);
    let mut lanes = Vec::new();
    for (n, apply) in (1..).zip(cases) {
        if n != 1 {
            open_lane(&f, n);
        }
        let first = supplement_to(&f, n, &format!("l{n}-s1"), 1);
        let second = supplement_to(&f, n, &format!("l{n}-s2"), 1);
        let rowid = f.rowid(&first);
        apply(&f, &first);
        lanes.push((n, rowid, second));
    }
    let before = f.notices();

    assert_eq!(
        f.h().claim_lane_deliveries(request(100)).unwrap(),
        LaneClaimResult::Empty
    );
    assert_eq!(f.notices(), before);

    for (n, rowid, second) in &lanes {
        let claim = claimed(&f, of_lane(*n, 100));
        assert_eq!(ids(&claim), [second.as_str()], "lane {n}");
        f.assert_only_retired(&before, *rowid);
        assert_eq!(delivery_of(&f, *n, 1), LaneInstructionDelivery::Withdrawn);
    }
    let listed = issues(&f, "lead");
    for (n, ..) in &lanes {
        assert!(
            listed.iter().any(|row| {
                row.lane_id.as_deref() == Some(format!("lane-{n}").as_str())
                    && row.instruction_seq == Some(1)
                    && row.state == LaneNoticeState::Withdrawn
            }),
            "lane {n}: {listed:?}"
        );
    }
}

/// Lane `n` as a management change left it in a build that restamped queued instructions
/// instead of withdrawing them: its revision raised and its pending notices carried to it.
fn restamp(f: &Fixture, n: u32) {
    let revision = format!("(SELECT management_revision FROM lanes WHERE lane_id='lane-{n}')");
    f.h()
        .execute_batch_for_test(&format!(
            "UPDATE lanes SET management_revision=management_revision+1 WHERE lane_id='lane-{n}';
             UPDATE lane_notifications SET management_revision={revision},
                 payload=json_set(payload,'$.management_revision',{revision})
             WHERE lane_id='lane-{n}' AND state='pending';"
        ))
        .unwrap();
}

// Given: two lanes restamped to a later revision, one of which then lost the restamp of its
//        oldest instruction
// When: their threads claim
// Then: the instruction of the earlier revision is withdrawn; the restamped one is delivered
#[test]
fn a_readable_instruction_of_an_earlier_revision_is_withdrawn_and_a_restamped_one_is_kept() {
    let f = Fixture::new();
    open(&f);
    open_lane(&f, 2);
    let mut lanes = Vec::new();
    for n in [1, 2] {
        let first = supplement_to(&f, n, &format!("l{n}-s1"), 1);
        restamp(&f, n);
        let second = supplement_to(&f, n, &format!("l{n}-s2"), 2);
        lanes.push((first, second));
    }
    let (stale, next) = &lanes[0];
    damage(&f, stale, "management_revision=1");
    rewrite(&f, stale, |notice| notice.management_revision = 1);
    let before = f.notices();

    assert_eq!(ids(&claimed(&f, of_lane(1, 100))), [next.as_str()]);
    f.assert_only_retired(&before, f.rowid(stale));
    assert_eq!(ids(&claimed(&f, of_lane(2, 100))), [lanes[1].0.as_str()]);
}

#[test]
fn withdrawing_alone_is_committed_without_a_lease() {
    let f = Fixture::new();
    open(&f);
    let first = supplement_to(&f, 1, "s1", 1);
    damage(&f, &first, "payload='not json'");
    let before = f.notices();

    assert_eq!(
        f.h().claim_lane_deliveries(of_lane(1, 100)).unwrap(),
        LaneClaimResult::Empty
    );
    f.assert_only_retired(&before, f.rowid(&first));
    assert_eq!(delivery(&f, 1), LaneInstructionDelivery::Withdrawn);
    assert_eq!(lease_of(&f, LANE_THREAD), None);
    assert_eq!(
        f.h().claim_lane_deliveries(of_lane(1, 101)).unwrap(),
        LaneClaimResult::Empty
    );
}

// Given: lanes with more unusable instructions at the head than one claim withdraws
// When: their threads claim
// Then: each claim withdraws at most a page, judges one more, and delivers an instruction only
//       once it reaches a usable one
#[test]
fn more_than_a_page_of_unreadable_instructions_is_withdrawn_over_two_claims() {
    let f = Fixture::new();
    open(&f);
    open_lane(&f, 2);
    open_lane(&f, 3);
    let queue = |n: u32, unreadable: usize, total: usize| {
        let queued: Vec<String> = (1..=total)
            .map(|seq| supplement_to(&f, n, &format!("l{n}-s{seq}"), 1))
            .collect();
        for id in &queued[..unreadable] {
            damage(&f, id, "payload='not json'");
        }
        queued
    };
    let (first, second, third) = (queue(1, 21, 22), queue(2, 21, 22), queue(3, 20, 21));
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
    let answer: String = f
        .sql()
        .query_row(
            "SELECT notification_id FROM lane_notifications WHERE event_kind='answer'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    enqueue(&f, 2, "lead", "thread-2", LaneNotificationKind::Milestone);
    let before = f.notices();
    let withdrawn = |queued: &[String]| {
        for id in &queued[..LANE_DELIVERY_PAGE_MAX] {
            f.assert_only_retired(&before, f.rowid(id));
        }
    };

    let claim = claimed(&f, of_lane(1, 100));
    assert_eq!(ids(&claim), [answer.as_str()]);
    withdrawn(&first);
    f.assert_unchanged(&before, f.rowid(&first[20]));
    assert!(
        issues(&f, "lead")
            .iter()
            .any(|row| row.instruction_seq == Some(21) && row.holds_back_instructions)
    );
    receive(&f, &claim, None, 101);
    f.h().ack_lane_delivery(claim, 102).unwrap();
    let claim = claimed(&f, of_lane(1, 300));
    assert_eq!(ids(&claim), [first[21].as_str()]);
    f.assert_only_retired(&before, f.rowid(&first[20]));

    let mut passive = of_lane(2, 100);
    passive.allow_non_waking = false;
    assert_eq!(
        f.h().claim_lane_deliveries(passive).unwrap(),
        LaneClaimResult::Empty
    );
    withdrawn(&second);
    assert_eq!(lease_of(&f, "thread-2"), None);
    assert_eq!(
        f.count("lane_notifications WHERE destination_thread_id='thread-2' AND event_kind='milestone' AND state='pending' AND claim_epoch IS NULL"),
        1
    );

    assert_eq!(ids(&claimed(&f, of_lane(3, 100))), [third[20].as_str()]);
    withdrawn(&third);
}

#[test]
fn no_instruction_is_withdrawn_under_stop_stale_epoch_or_live_lease() {
    let f = Fixture::new();
    open(&f);
    let first = supplement_to(&f, 1, "s1", 1);
    damage(&f, &first, "destination_thread_id='lead'");
    let before = f.notices();
    let destination = |assignment: &str| {
        f.sql()
            .execute(
                &format!(
                    "UPDATE lane_delivery_destinations SET {assignment} WHERE thread_id='thread-1'"
                ),
                [],
            )
            .unwrap();
    };

    assert!(
        f.h()
            .claim_lane_deliveries(thread_request(1, 0, 100))
            .is_err()
    );
    assert_eq!(f.notices(), before);
    destination("stopped=1");
    assert_eq!(
        f.h().claim_lane_deliveries(of_lane(1, 100)).unwrap(),
        LaneClaimResult::Stopped
    );
    assert_eq!(
        f.h().claim_lane_deliveries(request(100)).unwrap(),
        LaneClaimResult::Empty
    );
    assert_eq!(f.notices(), before);
    destination("stopped=0,lease_until_ns=200");
    assert_eq!(
        f.h().claim_lane_deliveries(of_lane(1, 100)).unwrap(),
        LaneClaimResult::Busy
    );
    assert_eq!(f.notices(), before);
}

#[test]
fn a_failed_claim_rolls_back_its_withdrawals() {
    let f = Fixture::new();
    open(&f);
    let first = supplement_to(&f, 1, "s1", 1);
    let second = supplement_to(&f, 1, "s2", 1);
    damage(&f, &first, "payload='not json'");
    let before = f.notices();
    f.sql()
        .execute_batch("CREATE TRIGGER fail_claim BEFORE UPDATE OF claim_epoch ON lane_delivery_destinations BEGIN SELECT RAISE(ABORT,'injected'); END;")
        .unwrap();

    assert!(f.h().claim_lane_deliveries(of_lane(1, 100)).is_err());
    assert_eq!(f.notices(), before);
    f.sql().execute_batch("DROP TRIGGER fail_claim").unwrap();
    assert_eq!(ids(&claimed(&f, of_lane(1, 100))), [second.as_str()]);
    f.assert_only_retired(&before, f.rowid(&first));
}

// Given: lanes whose oldest instruction the tombstone fence keeps, for its sender or its
//        destination column, one of them also of an earlier revision
// When: their threads claim
// Then: the next instruction is delivered, and the fenced one stays queued and unchanged
#[test]
fn an_instruction_the_tombstone_fence_keeps_is_passed_over_unchanged() {
    let f = Fixture::new();
    open(&f);
    open_lane(&f, 2);
    open_lane(&f, 3);
    let mut lanes = Vec::new();
    for n in 1..=3 {
        let first = supplement_to(&f, n, &format!("l{n}-s1"), 1);
        let revision = if n == 3 {
            restamp(&f, n);
            2
        } else {
            1
        };
        let second = supplement_to(&f, n, &format!("l{n}-s2"), revision);
        lanes.push((n, first, second));
    }
    damage(&f, &lanes[0].1, "event_kind='future_kind'");
    damage(&f, &lanes[1].1, "destination_thread_id='thread-x'");
    damage(&f, &lanes[2].1, "destination_thread_id='thread-y'");
    // The third one is also behind the lane's revision.
    damage(&f, &lanes[2].1, "management_revision=1");
    for thread in ["lead", "thread-x", "thread-y"] {
        tombstone(&f, thread);
    }
    let before = f.notices();

    for (n, first, second) in &lanes {
        assert_eq!(ids(&claimed(&f, of_lane(*n, 100))), [second.as_str()]);
        f.assert_unchanged(&before, f.rowid(first));
        let lane = format!("lane-{n}");
        let oldest = f
            .h()
            .lane_oldest_queued_instruction(&lane)
            .unwrap()
            .unwrap();
        assert_eq!(
            (oldest.instruction_seq, oldest.accepted_management_revision),
            (1, 1)
        );
        assert_eq!(delivery_of(&f, *n, 1), LaneInstructionDelivery::Queued);
        for thread in [format!("thread-{n}"), "lead".to_owned()] {
            assert!(
                issues(&f, &thread).iter().any(|row| {
                    row.lane_id.as_deref() == Some(lane.as_str())
                        && row.instruction_seq == Some(1)
                        && row.state == LaneNoticeState::Pending
                        && !row.holds_back_instructions
                }),
                "{lane} to {thread}"
            );
        }
    }
}

// Given: a lead's notice that holds the receipt ID of the lane's oldest instruction
// When: the lane's thread claims
// Then: the instruction is withdrawn, the next is received, and the holder is left unchanged
#[test]
fn an_instruction_whose_receipt_id_is_held_is_withdrawn_and_the_holder_is_left_unchanged() {
    let f = Fixture::new();
    open(&f);
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    let holder: String = f
        .sql()
        .query_row(
            "SELECT notification_id FROM lane_notifications WHERE event_kind='ready'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let first = supplement_to(&f, 1, "s1", 1);
    let second = supplement_to(&f, 1, "s2", 1);
    let taken = format!("lane-notification:{first}");
    damage(&f, &holder, &format!("receipt_prompt_id='{taken}'"));
    let before = f.notices();

    let claim = claimed(&f, of_lane(1, 100));
    assert_eq!(ids(&claim), [second.as_str()]);
    receive(&f, &claim, None, 101);
    f.h().ack_lane_delivery(claim, 102).unwrap();
    f.assert_only_retired(&before, f.rowid(&first));
    f.assert_unchanged(&before, f.rowid(&holder));
    assert_eq!(
        f.count(&format!("host_input_receipts WHERE prompt_id='{taken}'")),
        0
    );
    let listed = issues(&f, "lead");
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].instruction_seq, None);
    assert_eq!(listed[0].problem, LaneNoticeProblem::ReceiptUnproven);
}

#[test]
fn a_later_instruction_of_an_unknown_kind_waits_for_its_turn() {
    let f = Fixture::new();
    open(&f);
    let queued: Vec<String> = ["s1", "s2", "s3"]
        .iter()
        .map(|operation| supplement_to(&f, 1, operation, 1))
        .collect();
    damage(&f, &queued[1], "event_kind='future_kind'");
    let before = f.notices();

    let claim = claimed(&f, of_lane(1, 100));
    assert_eq!(ids(&claim), [queued[0].as_str()]);
    f.assert_unchanged(&before, f.rowid(&queued[1]));
    receive(&f, &claim, None, 101);
    f.h().ack_lane_delivery(claim, 102).unwrap();
    assert_eq!(ids(&claimed(&f, of_lane(1, 300))), [queued[2].as_str()]);
    f.assert_only_retired(&before, f.rowid(&queued[1]));
}

// Given: close records as this build, an older build and a damaged row would hold them
// When: each is asked how many instructions it withdrew
// Then: only an object answers with a count or "not counted"; everything else is unreadable,
//       and none of them is an error
#[test]
fn a_close_record_answers_with_a_count_not_counted_or_unreadable() {
    let f = Fixture::new();
    open(&f);
    let insert = |close_id: &str, payload: &dyn rusqlite::ToSql| {
        f.sql()
            .execute(
                "INSERT INTO lane_closes(close_id,lane_id,kind,payload) VALUES (?1,'lane-1','human_closed',?2)",
                rusqlite::params![close_id, payload],
            )
            .unwrap();
    };
    let read = |close_id: &str| f.h().lane_close_withdrawal(close_id.into()).unwrap();
    for (id, payload, expected) in [
        ("old", r#"{"close_id":"old"}"#, CloseWithdrawal::NotCounted),
        (
            "null",
            r#"{"withdrawn_instructions":null}"#,
            CloseWithdrawal::NotCounted,
        ),
        (
            "two",
            r#"{"withdrawn_instructions":2}"#,
            CloseWithdrawal::Count(2),
        ),
        ("junk", "not json", CloseWithdrawal::Unreadable),
        ("array", "[]", CloseWithdrawal::Unreadable),
        ("bool", "true", CloseWithdrawal::Unreadable),
        ("number", "1", CloseWithdrawal::Unreadable),
        ("string", r#""x""#, CloseWithdrawal::Unreadable),
        ("root-null", "null", CloseWithdrawal::Unreadable),
        (
            "true",
            r#"{"withdrawn_instructions":true}"#,
            CloseWithdrawal::Unreadable,
        ),
        (
            "text",
            r#"{"withdrawn_instructions":"2"}"#,
            CloseWithdrawal::Unreadable,
        ),
        (
            "negative",
            r#"{"withdrawn_instructions":-1}"#,
            CloseWithdrawal::Unreadable,
        ),
        (
            "fraction",
            r#"{"withdrawn_instructions":1.5}"#,
            CloseWithdrawal::Unreadable,
        ),
    ] {
        insert(id, &payload);
        assert_eq!(read(id), expected, "{id}: {payload}");
    }
    assert_eq!(read("missing"), CloseWithdrawal::Unreadable);
    // The TEXT column turns a number into text, so it reads as a root that is not an object.
    insert("integer", &42i64);
    assert_eq!(read("integer"), CloseWithdrawal::Unreadable);
    // Column decode failures: a blob, and stored text that is not UTF-8.
    insert("blob", &vec![0xffu8]);
    f.sql()
        .execute(
            "INSERT INTO lane_closes(close_id,lane_id,kind,payload) VALUES ('utf8','lane-1','human_closed',CAST(X'FF' AS TEXT))",
            [],
        )
        .unwrap();
    for id in ["blob", "utf8"] {
        let raw: rusqlite::Result<String> = f.sql().query_row(
            "SELECT payload FROM lane_closes WHERE close_id=?1",
            [id],
            |r| r.get(0),
        );
        assert!(
            StorageError::from(raw.unwrap_err()).is_data_decode_error(),
            "{id}"
        );
        assert_eq!(read(id), CloseWithdrawal::Unreadable, "{id}");
    }
}

// Given: an instruction receipt stored before closes withdrew instructions, and a close whose
//        stored count is of the wrong type
// When: the send and the close are retried
// Then: the old receipt replays without a close; the close retry fails instead of answering
#[test]
fn old_receipts_replay_and_a_close_retry_reports_a_damaged_count() {
    let f = Fixture::new();
    open(&f);
    let sent = supplement(&f, "s1", 1);
    let stored: String = f
        .sql()
        .query_row(
            "SELECT result_json FROM lane_instruction_receipts WHERE operation_id='s1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!stored.contains("withdrawn_by_close"), "{stored}");
    let request = human_close(&f, LaneCloseKind::HumanClosed);
    let closed = f.h().close_lane(request.clone()).unwrap();
    let replayed = supplement(&f, "s1", 1);
    assert!(replayed.replayed);
    assert_eq!(replayed.withdrawn_by_close, sent.withdrawn_by_close);
    assert_eq!(replayed.withdrawn_by_close, None);

    let mut record: serde_json::Value = serde_json::from_str(
        &f.sql()
            .query_row(
                "SELECT payload FROM lane_closes WHERE close_id=?1",
                [&closed.close_id],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    record["withdrawn_instructions"] = serde_json::Value::Bool(true);
    // The row another build could have written: the immutability trigger is dropped and
    // restored in one transaction.
    let mut conn = f.sql();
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
    tx.execute(
        "UPDATE lane_closes SET payload=?2 WHERE close_id=?1",
        rusqlite::params![closed.close_id, record.to_string()],
    )
    .unwrap();
    tx.execute_batch(&trigger).unwrap();
    tx.commit().unwrap();

    let error = f.h().close_lane(request).unwrap_err();
    assert!(error.is_data_decode_error(), "{error}");
}

// Given: the lane side holds a claim on a queued instruction
// When: a close commits while the lease is valid
// Then: the claim fails as stale at validation and acceptance, its NACK releases it, and after
//       a brief revision the next claim carries that revision
#[test]
fn a_close_makes_a_claimed_instruction_stale_and_the_nack_releases_it() {
    let f = Fixture::new();
    let owner = open(&f);
    supplement(&f, "s1", 1);
    let claim = lane_claim(&f, &owner, 10);
    f.h()
        .validate_lane_delivery_claim(claim.clone(), 11)
        .unwrap();

    assert_eq!(close_by_person(&f).withdrawn_instructions, Some(1));

    let stale = |result: Result<(), StorageError>| {
        assert!(
            matches!(
                result,
                Err(StorageError::LaneDeliveryConflict("stale_notification"))
            ),
            "{result:?}"
        );
    };
    stale(f.h().validate_lane_delivery_claim(claim.clone(), 12));
    let mut write = snapshot();
    write.record.run_id = "run-1".into();
    f.h().upsert_run_context(&write.record).unwrap();
    stale(
        f.h()
            .accept_lane_delivery(claim.clone(), write, 12)
            .map(|_| ()),
    );
    f.h()
        .nack_lane_delivery(claim, LaneDeliveryNack::BindingConflict, 13)
        .unwrap();
    assert_eq!(delivery(&f, 1), LaneInstructionDelivery::Withdrawn);
    revise(&f, "r1", 1);
    let next = lane_claim(&f, &owner, 14);
    assert!(
        matches!(
            next.notifications.as_slice(),
            [LaneNotification {
                kind: LaneNotificationKind::Instruction { instruction_seq: 2 },
                ..
            }]
        ),
        "{next:?}"
    );
}

#[test]
fn a_close_after_the_lease_expired_leaves_a_stale_claim() {
    let f = Fixture::new();
    let owner = open(&f);
    supplement(&f, "s1", 1);
    let claim = lane_claim(&f, &owner, 10);
    close_by_person(&f);
    let result = f.h().validate_lane_delivery_claim(claim, 1_000);
    assert!(
        matches!(
            result,
            Err(StorageError::LaneDeliveryConflict("stale_claim"))
        ),
        "{result:?}"
    );
}

#[test]
fn an_undecodable_instruction_notice_does_not_stop_the_close() {
    let f = Fixture::new();
    open(&f);
    supplement(&f, "s1", 1);
    f.sql()
        .execute(
            "UPDATE lane_notifications SET payload='{' WHERE event_kind='instruction'",
            [],
        )
        .unwrap();
    assert_eq!(close_by_person(&f).withdrawn_instructions, Some(1));
    assert_eq!(delivery(&f, 1), LaneInstructionDelivery::Withdrawn);
}

fn report_ready(f: &Fixture, at: i64) -> u64 {
    let mut ready = report(LaneStatus::Ready);
    ready.artifact_revision = None;
    f.h()
        .append_lane_report("lane-1", 1, ready, at)
        .unwrap()
        .report
        .brief_revision
}

// Given: a received revision, then one withdrawn by a close and a later one
// When: the lane reports before and after it receives the later one
// Then: the report stays at the last received revision until the later one is received,
//       before and after the ACK, and that Ready can then be closed by the lead
#[test]
fn a_report_after_a_withdrawal_follows_the_later_received_revision() {
    let f = Fixture::new();
    let owner = open(&f);
    revise(&f, "r1", 1);
    let claim = lane_claim(&f, &owner, 10);
    let revision = receive(&f, &claim, None, 11);
    f.h().ack_lane_delivery(claim, 12).unwrap();
    revise(&f, "r2", 2);
    assert_eq!(close_by_person(&f).withdrawn_instructions, Some(1));
    // Revision numbers start at 1 with the opening brief, so r1 made revision 2.
    assert_eq!(report_ready(&f, 13), 2);
    revise(&f, "r3", 3);
    assert_eq!(report_ready(&f, 14), 2);
    let claim = lane_claim(&f, &owner, 20);
    receive(&f, &claim, Some(revision), 21);
    assert_eq!(report_ready(&f, 22), 4);
    f.h().close_lane(close_now(&f)).unwrap();
    f.h().ack_lane_delivery(claim, 23).unwrap();
    assert_eq!(report_ready(&f, 24), 4);
}

// Given: a later revision received after a withdrawn one, then another one withdrawn
// When: the lane reports Ready and the lead closes it
// Then: the report is at the received revision, which is stale for the current brief
#[test]
fn a_ready_behind_a_newer_withdrawn_revision_is_stale() {
    let f = Fixture::new();
    let owner = open(&f);
    revise(&f, "r2", 1);
    close_by_person(&f);
    revise(&f, "r3", 2);
    let claim = lane_claim(&f, &owner, 10);
    receive(&f, &claim, None, 11);
    f.h().ack_lane_delivery(claim, 12).unwrap();
    revise(&f, "r4", 3);
    assert_eq!(close_by_person(&f).withdrawn_instructions, Some(1));
    assert_eq!(report_ready(&f, 13), 3);
    rejected(
        f.h().close_lane(close_now(&f)),
        LaneOperationError::StaleBrief,
    );
}
