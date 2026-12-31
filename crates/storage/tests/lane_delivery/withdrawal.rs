//! ADR 0044 §5: an explicit close withdraws the lane's undelivered instructions. These run the
//! production writer: what the close leaves of a claim, what its record says to a reader, and
//! which brief revision a later report is bound to.
use super::*;
use storage::lane_instructions::*;

const LANE_THREAD: &str = "thread-1";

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
