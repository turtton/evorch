//! A stored notice this build cannot use does not stand in for, absorb or block another write
//! of the same lane.
use super::*;

fn working(f: &Fixture, n: u32) {
    f.h()
        .append_lane_report_with_delivery(format!("lane-{n}"), 1, report(LaneStatus::Working), 2)
        .unwrap();
}
/// The milestone notices of lane `n`, oldest first.
fn milestones(f: &Fixture, n: u32) -> Vec<String> {
    let sql = f.sql();
    let mut statement = sql
        .prepare("SELECT notification_id FROM lane_notifications WHERE lane_id=?1 AND event_kind='milestone' ORDER BY rowid")
        .unwrap();
    statement
        .query_map([format!("lane-{n}")], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}
fn question_notice(f: &Fixture, n: u32, q: u32) -> String {
    f.sql()
        .query_row(
            "SELECT notification_id FROM lane_notifications WHERE event_kind='question' AND json_extract(payload,'$.kind.question_id')=?1",
            [question(n, q).id],
            |r| r.get(0),
        )
        .unwrap()
}

// Given: an unreadable milestone never claimed, and an accepted one whose claim was released
// When: each lane reports progress again
// Then: a new notice is queued beside the old one, which is left as it is, and delivered
#[test]
fn a_damaged_milestone_is_not_merged_into() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.lane(2, LanePolicy::Attached);
    working(&f, 2);
    let received = milestones(&f, 2).remove(0);
    f.h()
        .accept_lane_delivery(claim(&f.h(), 100), snapshot(), 101)
        .unwrap()
        .unwrap();
    working(&f, 1);
    let damaged = milestones(&f, 1).remove(0);
    damage(&f, &damaged, "payload='not json'");
    damage(&f, &received, "claim_epoch=NULL");
    let before = f.notices();

    working(&f, 1);
    working(&f, 2);

    let (first, second) = (milestones(&f, 1), milestones(&f, 2));
    assert_eq!((first.len(), second.len()), (2, 2));
    f.assert_unchanged(&before, f.rowid(&damaged));
    f.assert_unchanged(&before, f.rowid(&received));
    let claimed = claim(&f.h(), 300);
    let mut delivered = ids(&claimed);
    delivered.sort_unstable();
    let mut expected = [first[1].as_str(), second[1].as_str()];
    expected.sort_unstable();
    assert_eq!(delivered, expected);
    assert_eq!(f.state_of(f.rowid(&received)), "acked");
}

// Given: two question notices of one lane, one of which holds a payload that is not JSON
// When: the lead answers the other question
// Then: the answer is recorded and the damaged notice is left as it is
#[test]
fn a_damaged_question_notice_does_not_block_answering_another() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    f.create(1, 1, LaneDeliveryBinding::Bound);
    let damaged = question_notice(&f, 1, 1);
    damage(&f, &damaged, "payload='not json'");
    let before = f.notices();

    let answered = f
        .h()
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

    assert_eq!(answered.answer.as_deref(), Some("proceed"));
    f.assert_unchanged(&before, f.rowid(&damaged));
}

// Given: question notices that are unreadable, unprovably received, naming another question,
//        provably received and plain
// When: each lane reports that it waits for its question
// Then: only the last two stand in for the milestone
#[test]
fn a_waiting_report_is_covered_only_by_a_deliverable_or_received_notice() {
    let f = Fixture::new();
    for n in 1..=5 {
        f.lane(n, LanePolicy::Attached);
    }
    f.create(4, 0, LaneDeliveryBinding::Bound);
    f.h()
        .accept_lane_delivery(claim(&f.h(), 100), snapshot(), 101)
        .unwrap()
        .unwrap();
    for n in [1, 2, 3, 5] {
        f.create(n, 0, LaneDeliveryBinding::Bound);
    }
    damage(&f, &question_notice(&f, 1, 0), "payload=X'00'");
    damage(
        &f,
        &question_notice(&f, 2, 0),
        "receipt_prompt_id='lane-notification:other'",
    );
    rewrite(&f, &question_notice(&f, 3, 0), |notice| {
        notice.kind = LaneNotificationKind::Question {
            question_id: question(3, 1).id,
            routing_revision: 1,
        }
    });

    for (n, queued) in [(1, 1), (2, 1), (3, 1), (4, 0), (5, 0)] {
        f.h()
            .append_lane_report_with_delivery(
                format!("lane-{n}"),
                1,
                LaneReportInput {
                    question_refs: vec![question(n, 0).id],
                    needs_human: true,
                    artifact_revision: None,
                    ..report(LaneStatus::Waiting)
                },
                5,
            )
            .unwrap();
        assert_eq!(milestones(&f, n).len(), queued, "lane {n}");
    }
}
