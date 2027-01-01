//! The notice that tells a lead instructions were withdrawn: one row per cause and change, and
//! no reason to wake a finished lead.
use super::*;

fn notice(lane: u32, kind: LaneNotificationKind) -> LaneNotification {
    LaneNotification {
        notification_id: String::new(),
        lane_id: format!("lane-{lane}"),
        management_revision: 1,
        source_thread_id: format!("thread-{lane}"),
        destination_thread_id: "lead".into(),
        kind,
        report_seq: None,
        created_at_ns: 2,
    }
}
fn withdrawal(lane: u32, cause: WithdrawalCause, change_revision: u64) -> LaneNotification {
    notice(
        lane,
        LaneNotificationKind::InstructionsWithdrawn {
            withdrawn_instructions: 2,
            cause,
            change_revision,
        },
    )
}
fn wake_claim(f: &Fixture) -> LaneClaimResult {
    let mut wake = request(10);
    wake.allow_non_waking = false;
    f.h().claim_lane_deliveries(wake).unwrap()
}

// Given: a lane led by a local lead
// When: its withdrawal notices are queued for each cause and two changes, and each once more
// Then: each cause and change is one row with its own ID, the retry returns that ID and the
//       payload reads back as it was queued
#[test]
fn a_withdrawal_notice_is_keyed_by_its_cause_and_change() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    let causes = [
        (WithdrawalCause::ManagementChange, "management_change"),
        (WithdrawalCause::UpdateClosedLane, "update_closed_lane"),
        (
            WithdrawalCause::UpdateEarlierManagement,
            "update_earlier_management",
        ),
    ];
    let mut ids = std::collections::BTreeSet::new();
    for (cause, name) in causes {
        for change in [1, 2] {
            let queued = withdrawal(1, cause, change);
            let id = f.h().enqueue_lane_notice_for_test(queued.clone()).unwrap();
            assert_eq!(
                f.h().enqueue_lane_notice_for_test(queued.clone()).unwrap(),
                id
            );
            let (kind, key, payload): (String, String, String) = f
                .sql()
                .query_row(
                    "SELECT event_kind,semantic_key,payload FROM lane_notifications WHERE notification_id=?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(kind, INSTRUCTIONS_WITHDRAWN);
            assert_eq!(key, format!("{name}:{change}"));
            let stored: LaneNotification = serde_json::from_str(&payload).unwrap();
            assert_eq!(
                stored,
                LaneNotification {
                    notification_id: id.clone(),
                    ..queued
                }
            );
            let value = serde_json::to_value(&stored.kind).unwrap();
            assert_eq!(value["kind"], INSTRUCTIONS_WITHDRAWN);
            assert_eq!(value["cause"], name);
            ids.insert(id);
        }
    }
    assert_eq!(ids.len(), 6);
    assert_eq!(f.count("lane_notifications"), 6);
}

// Given: a finished lead with a Ready report of one lane and a withdrawal of the same lane or
//        of another
// When: the report wakes it and it receives both
// Then: only the report's lane counts a wake, once
#[test]
fn a_withdrawal_notice_does_not_advance_the_wake_guard() {
    for withdrawn in [1, 2] {
        let f = Fixture::new();
        f.lane(1, LanePolicy::Attached);
        f.lane(2, LanePolicy::Attached);
        f.h()
            .enqueue_lane_notice_for_test(notice(
                1,
                LaneNotificationKind::Ready {
                    revision: None,
                    request_revision: 0,
                },
            ))
            .unwrap();
        f.h()
            .enqueue_lane_notice_for_test(withdrawal(
                withdrawn,
                WithdrawalCause::ManagementChange,
                1,
            ))
            .unwrap();
        let LaneClaimResult::Claimed(claim) = wake_claim(&f) else {
            panic!("expected completed-root wake claim");
        };
        assert_eq!(claim.notifications.len(), 2);
        assert!(
            f.h()
                .accept_lane_delivery(claim, snapshot(), 11)
                .unwrap()
                .is_some()
        );
        for (lane, wakes) in [(1, 1), (2, 0)] {
            assert_eq!(
                f.h()
                    .lane_wake_guard(format!("lane-{lane}"))
                    .unwrap()
                    .no_progress_batches,
                wakes,
                "lane {lane}, withdrawal of lane {withdrawn}"
            );
        }
    }
}

// Given: a finished lead with only a withdrawal notice
// When: it is claimed for a wake
// Then: nothing is claimed and the notice stays pending for a lead that is running
#[test]
fn a_withdrawal_notice_alone_is_not_claimed_to_wake_a_lead() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    let id = f
        .h()
        .enqueue_lane_notice_for_test(withdrawal(1, WithdrawalCause::ManagementChange, 1))
        .unwrap();
    assert_eq!(wake_claim(&f), LaneClaimResult::Empty);
    let pending = f
        .h()
        .lane_inbox("lead".into(), String::new())
        .unwrap()
        .into_iter()
        .map(|n| n.notification_id)
        .collect::<Vec<_>>();
    assert_eq!(pending, [id]);
}
