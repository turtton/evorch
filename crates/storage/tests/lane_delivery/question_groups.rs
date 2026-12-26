//! One notice per question group for a local lead, naming its first member, and the group
//! line that is presented with it.
use super::*;
use management::manage;
use std::collections::HashMap;
use storage::lane_management::*;

fn ask(f: &Fixture, n: u32, questions: &[UserQuestion]) {
    f.h()
        .create_lane_questions(
            format!("lane-{n}"),
            questions.to_vec(),
            QuestionRequester {
                run_id: format!("run-{n}"),
                root_run_id: format!("run-{n}"),
                thread_id: format!("thread-{n}"),
            },
            LaneDeliveryBinding::Bound,
            2,
        )
        .unwrap();
}
/// Five questions whose bodies are `body_bytes` long.
fn large(n: u32, nonce: &str, body_bytes: usize) -> Vec<UserQuestion> {
    let mut questions = group(n, nonce, 5);
    for question in &mut questions {
        question.body = "b".repeat(body_bytes);
    }
    questions
}
fn ready(f: &Fixture, n: u32) {
    f.lane(n, LanePolicy::Attached);
    f.h()
        .append_lane_report_with_delivery(format!("lane-{n}"), 1, report(LaneStatus::Ready), 3)
        .unwrap();
}
/// Lane 1, led by "lead", has asked `questions` at once.
fn asked(questions: &[UserQuestion]) -> Fixture {
    let f = Fixture::new();
    lead_thread(&f);
    f.lane(1, LanePolicy::Attached);
    ask(&f, 1, questions);
    f
}
/// The question each question notice names, with the notice's state.
fn question_notices(f: &Fixture) -> Vec<(String, String)> {
    f.sql()
        .prepare("SELECT json_extract(payload,'$.kind.question_id'),state FROM lane_notifications WHERE event_kind='question' ORDER BY 1")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}
fn notices_in(ids: &[&UserQuestion], state: &str) -> Vec<(String, String)> {
    ids.iter().map(|q| (q.id.clone(), state.into())).collect()
}
fn pending(f: &Fixture) -> u64 {
    f.sql()
        .query_row(
            "SELECT COUNT(*) FROM lane_notifications WHERE state='pending'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}
/// The group lines of a claim, keyed by the question its notice names.
fn lines(f: &Fixture, batch: &LaneDeliveryClaim, now: i64) -> HashMap<String, String> {
    let mut by_notice = f
        .h()
        .lane_delivery_unreceived_question_groups(batch.clone(), now)
        .unwrap();
    let lines = batch
        .notifications
        .iter()
        .filter_map(|notice| {
            let line = by_notice.remove(&notice.notification_id)?;
            let LaneNotificationKind::Question { question_id, .. } = &notice.kind else {
                panic!("a group line of a notice that is no question");
            };
            Some((question_id.clone(), line))
        })
        .collect();
    assert!(by_notice.is_empty());
    lines
}
fn deliver(f: &Fixture, batch: LaneDeliveryClaim, now: i64) {
    f.h()
        .accept_lane_delivery(batch.clone(), snapshot(), now)
        .unwrap();
    f.h().ack_lane_delivery(batch, now + 1).unwrap();
}
fn value(line: &str) -> serde_json::Value {
    serde_json::from_str(line).unwrap()
}

#[test]
fn a_group_has_one_notice_that_presents_every_question_once() {
    let mut questions = group(1, "w", 3);
    questions[1].options = vec!["a".into(), "b".into()];
    questions[1].blocking = false;
    let f = asked(&questions);
    assert_eq!(
        question_notices(&f),
        notices_in(&[&questions[0]], "pending")
    );
    assert_eq!(f.count("lane_delivery_keys"), 1);

    let batch = claim(&f.h(), 10);
    assert!(matches!(
        batch.notifications[0].kind,
        LaneNotificationKind::Question {
            routing_revision: 1,
            ..
        }
    ));
    // The exact shape a lead's host may read.
    assert_eq!(
        lines(&f, &batch, 11),
        HashMap::from([(
            "question-w-0".to_owned(),
            concat!(
                r#"{"question_group":{"group_id":"qgroup-w","title":"choose scope","management_revision":1,"routing_revision":1,"questions":["#,
                r#"{"question_id":"question-w-0","heading":"scope 0","body":"choose scope 0","options":[],"blocking":true},"#,
                r#"{"question_id":"question-w-1","heading":"scope 1","body":"choose scope 1","options":["a","b"],"blocking":false},"#,
                r#"{"question_id":"question-w-2","heading":"scope 2","body":"choose scope 2","options":[],"blocking":true}]}}"#,
            )
            .to_owned()
        )])
    );
    deliver(&f, batch, 12);
    assert_eq!(pending(&f), 0);
}

#[test]
fn forwarding_a_childs_group_queues_one_notice() {
    let f = Fixture::new();
    started(&f);
    let mut record = snapshot().record;
    record.run_id = "child".into();
    record.parent_run_id = Some("run-1".into());
    f.h().upsert_run_context(&record).unwrap();
    let mut questions = group(1, "fw", 3);
    for question in &mut questions {
        question.run_id = "child".into();
        question.root_run_id = "run-1".into();
    }
    f.h().create_user_questions(questions.clone()).unwrap();

    f.h()
        .forward_lane_question_group(ForwardLaneGroup {
            caller_root: "run-1".into(),
            group_id: questions[0].group_id.clone(),
            expected_lane_generation: 1,
            expected_management_revision: 1,
            operation_id: "forward".into(),
            at_ns: 3,
        })
        .unwrap();

    assert_eq!(
        question_notices(&f),
        notices_in(&[&questions[0]], "pending")
    );
    let batch = claim(&f.h(), 10);
    let line = value(&lines(&f, &batch, 11)[&questions[0].id]);
    assert_eq!(
        line["question_group"]["questions"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn rows_written_per_member_are_all_delivered_and_only_the_first_presents_the_group() {
    for first_already_read in [false, true] {
        let questions = group(1, "old", 3);
        let f = asked(&questions);
        legacy_rows(&f, &questions);
        if first_already_read {
            f.sql()
                .execute(
                    "UPDATE lane_notifications SET state='acked' WHERE json_extract(payload,'$.kind.question_id')=?1",
                    [&questions[0].id],
                )
                .unwrap();
        }

        let batch = claim(&f.h(), 10);
        assert_eq!(
            batch.notifications.len(),
            if first_already_read { 2 } else { 3 }
        );
        let presented: Vec<_> = lines(&f, &batch, 11).into_keys().collect();
        assert_eq!(
            presented,
            if first_already_read {
                vec![]
            } else {
                vec![questions[0].id.clone()]
            }
        );
        deliver(&f, batch, 12);
        assert_eq!(
            question_notices(&f),
            notices_in(&questions.iter().collect::<Vec<_>>(), "acked")
        );
    }
}

#[test]
fn a_group_at_the_creation_limits_is_summarised_and_claimed_alone() {
    let mut questions = large(1, "max", 2048);
    for question in &mut questions {
        question.group_title = "t".repeat(2048);
        question.heading = "h".repeat(128);
        question.options = vec!["o".repeat(256); 3];
    }
    let f = asked(&questions);

    let batch = claim(&f.h(), 10);
    assert_eq!(batch.notifications.len(), 1);
    let members = (0..5)
        .map(|i| {
            format!(
                r#"{{"question_id":"question-max-{i}","heading":"{}"}}"#,
                "h".repeat(128)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(
        lines(&f, &batch, 11)[&questions[0].id],
        format!(
            r#"{{"question_group":{{"group_id":"qgroup-max","title":"{}…","management_revision":1,"routing_revision":1,"questions":[{members}],"truncated":"bodies and options omitted; read lane_questions"}}}}"#,
            "t".repeat(256)
        )
    );
}

#[test]
fn a_group_too_large_to_present_reserves_nothing_and_holds_up_nothing() {
    let oversized = group(1, "big", 5);
    let f = asked(&oversized);
    oversize_headings(&f, &oversized[0].group_id);
    ready(&f, 2);
    f.lane(3, LanePolicy::Attached);
    let healthy = large(3, "ok", 1500);
    ask(&f, 3, &healthy);

    let batch = claim(&f.h(), 10);
    assert_eq!(batch.notifications.len(), 3);
    assert_eq!(
        lines(&f, &batch, 11).into_keys().collect::<Vec<_>>(),
        [healthy[0].id.clone()]
    );
    deliver(&f, batch, 12);
    assert_eq!(pending(&f), 0);
}

#[test]
fn a_damaged_member_leaves_the_notice_a_reference() {
    let questions = group(1, "hurt", 3);
    let f = asked(&questions);
    f.sql()
        .execute(
            "UPDATE user_questions SET payload=json_remove(payload,'$.heading') WHERE id=?1",
            [&questions[1].id],
        )
        .unwrap();

    let batch = claim(&f.h(), 10);
    assert_eq!(batch.notifications.len(), 1);
    assert!(lines(&f, &batch, 11).is_empty());
    deliver(&f, batch, 12);
    assert_eq!(pending(&f), 0);
}

#[test]
fn pages_keep_the_group_lines_within_the_budget_and_present_each_once() {
    let first = large(1, "one", 1500);
    let f = asked(&first);
    f.lane(2, LanePolicy::Attached);
    let second = large(2, "two", 1500);
    ask(&f, 2, &second);
    ready(&f, 3);

    let mut presented = Vec::new();
    let mut claims = 0;
    let mut now = 10;
    while let LaneClaimResult::Claimed(batch) = f.h().claim_lane_deliveries(request(now)).unwrap() {
        let lines = lines(&f, &batch, now + 1);
        let reserved: usize = lines.values().map(|line| line.len() + 1).sum();
        assert!(
            serde_json::to_string(&batch.notifications).unwrap().len() + reserved
                <= LANE_DELIVERY_PAGE_BYTES - LANE_DELIVERY_HEADER_RESERVE_BYTES
        );
        presented.extend(lines.into_keys());
        deliver(&f, batch, now + 2);
        claims += 1;
        now += 10;
    }
    assert_eq!(claims, 2);
    presented.sort_unstable();
    assert_eq!(presented, [first[0].id.clone(), second[0].id.clone()]);
    assert_eq!(pending(&f), 0);
}

#[test]
fn a_group_line_shares_the_page_with_a_forwarded_answer_only_when_both_fit() {
    for (body_bytes, first_claim) in [(1500, 1), (20, 2)] {
        let f = Fixture::new();
        lead_thread(&f);
        f.lane(1, LanePolicy::Attached);
        f.create(1, 0, LaneDeliveryBinding::Bound);
        f.h()
            .mutate_lane_question(mutation(0, LaneQuestionAction::RouteToUser))
            .unwrap();
        f.h()
            .answer_user_question(
                &question(1, 0).id,
                &"a".repeat(12 * 1024),
                &AnswerOrigin::Host {
                    channel: Default::default(),
                },
            )
            .unwrap();
        f.lane(2, LanePolicy::Attached);
        let questions = large(2, "with", body_bytes);
        ask(&f, 2, &questions);

        let batch = claim(&f.h(), 10);
        assert_eq!(batch.notifications.len(), first_claim, "{body_bytes}");
        if first_claim == 1 {
            let mut presented = lines(&f, &batch, 11).len();
            deliver(&f, batch, 12);
            let rest = claim(&f.h(), 20);
            assert_eq!(rest.notifications.len(), 1);
            presented += lines(&f, &rest, 21).len();
            assert_eq!(presented, 1);
        } else {
            assert_eq!(lines(&f, &batch, 11).len(), 1);
        }
    }
}

#[test]
fn a_group_answered_after_its_claim_is_neither_accepted_nor_claimed_again() {
    let questions = group(1, "late", 2);
    let f = asked(&questions);
    ready(&f, 2);
    let batch = claim(&f.h(), 10);
    assert_eq!(batch.notifications.len(), 2);

    f.h()
        .mutate_lane_question_group(LaneGroupMutation {
            lane_id: "lane-1".into(),
            group_id: questions[0].group_id.clone(),
            lead_thread_id: "lead".into(),
            expected_management_revision: 1,
            expected_routing_revision: 1,
            operation_id: "answer".into(),
            action: LaneGroupAction::Answer {
                answers: questions
                    .iter()
                    .map(|q| (q.id.clone(), "go".into()))
                    .collect(),
                origin: AnswerOrigin::LaneLead {
                    thread_id: "lead".into(),
                    run_id: "lead-root".into(),
                },
            },
            at_ns: 11,
        })
        .unwrap();

    assert!(
        f.h()
            .lane_delivery_unreceived_question_groups(batch.clone(), 12)
            .is_err()
    );
    assert!(
        f.h()
            .accept_lane_delivery(batch.clone(), snapshot(), 12)
            .is_err()
    );
    assert_eq!(f.count("host_input_receipts"), 0);
    f.h()
        .nack_lane_delivery(batch, LaneDeliveryNack::StorageFailed, 13)
        .unwrap();
    let again = claim(&f.h(), 20);
    assert_eq!(again.notifications.len(), 1);
    assert!(matches!(
        again.notifications[0].kind,
        LaneNotificationKind::Ready { .. }
    ));
}

#[test]
fn a_move_after_a_claim_fences_it_and_the_new_lead_gets_the_group() {
    let questions = group(1, "mv", 2);
    let f = asked(&questions);
    let thread = |id: &str, root: &str| storage::threads::ThreadUpsert {
        thread_id: id.into(),
        root_run_id: Some(root.into()),
        chat_role: Some("Orchestrator".into()),
        project_id: Some("project".into()),
        ..Default::default()
    };
    f.h()
        .upsert_threads_host(&[
            thread("thread-1", "run-1"),
            thread("lead", "lead-root"),
            thread("lead2", "lead2-root"),
        ])
        .unwrap();
    let mut root = snapshot().record;
    root.run_id = "lead2-root".into();
    root.name = "chat:Orchestrator:lead2".into();
    f.h().upsert_run_context(&root).unwrap();
    let old = claim(&f.h(), 10);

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

    assert!(matches!(
        f.h().accept_lane_delivery(old, snapshot(), 12),
        Err(StorageError::LaneDeliveryConflict("stale_claim"))
    ));
    let mut again = request(200);
    again.expected_destination_epoch = f
        .h()
        .lane_delivery_destination("lead".into())
        .unwrap()
        .unwrap()
        .epoch;
    assert_eq!(
        f.h().claim_lane_deliveries(again).unwrap(),
        LaneClaimResult::Empty
    );
    let mut new_lead = request(300);
    new_lead.destination_thread_id = "lead2".into();
    new_lead.owner.root_run_id = "lead2-root".into();
    let LaneClaimResult::Claimed(batch) = f.h().claim_lane_deliveries(new_lead).unwrap() else {
        panic!("the new lead has a notice");
    };
    assert_eq!(batch.notifications.len(), 1);
    let line = value(&lines(&f, &batch, 301)[&questions[0].id]);
    assert_eq!(line["question_group"]["management_revision"], 2);
    assert_eq!(line["question_group"]["routing_revision"], 2);
    assert_eq!(
        line["question_group"]["questions"][1]["body"],
        "choose scope 1"
    );
}

#[test]
fn a_restamp_for_the_same_lead_keeps_the_group_line() {
    let questions = group(1, "kept", 2);
    let f = asked(&questions);
    manage(
        &f,
        1,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary,
        },
    );

    let batch = claim(&f.h(), 10);
    let line = value(&lines(&f, &batch, 11)[&questions[0].id]);
    assert_eq!(line["question_group"]["management_revision"], 2);
    assert_eq!(line["question_group"]["routing_revision"], 1);
}
