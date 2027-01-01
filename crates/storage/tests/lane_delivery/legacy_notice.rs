//! A notice this build cannot read, know or match to its row, such as one written by an older
//! build, must not block the other notices of the same destination.
use super::*;

fn ready_id(f: &Fixture, n: u32) -> String {
    f.sql()
        .query_row(
            "SELECT notification_id FROM lane_notifications WHERE lane_id=?1 AND event_kind='ready'",
            [format!("lane-{n}")],
            |r| r.get(0),
        )
        .unwrap()
}
fn state(f: &Fixture, id: &str) -> String {
    f.sql()
        .query_row(
            "SELECT state FROM lane_notifications WHERE notification_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}
/// The shape persisted before `Ready.request_revision` existed.
fn make_legacy(f: &Fixture, id: &str) {
    let changed = f
        .sql()
        .execute(
            "UPDATE lane_notifications SET payload=json_remove(payload,'$.kind.request_revision') WHERE notification_id=?1",
            [id],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let payload: String = f
        .sql()
        .query_row(
            "SELECT payload FROM lane_notifications WHERE notification_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!payload.contains("request_revision"));
    assert!(serde_json::from_str::<LaneNotification>(&payload).is_err());
}
fn ready(f: &Fixture, n: u32, at: i64) {
    f.lane(n, LanePolicy::Attached);
    f.h()
        .append_lane_report_with_delivery(format!("lane-{n}"), 1, report(LaneStatus::Ready), at)
        .unwrap();
}

#[test]
fn undecodable_notice_is_set_aside_and_decodable_ones_are_claimed() {
    let f = Fixture::new();
    ready(&f, 1, 1);
    ready(&f, 2, 2);
    let (legacy, current) = (ready_id(&f, 1), ready_id(&f, 2));
    make_legacy(&f, &legacy);

    let claimed = claim(&f.h(), 100);
    let ids: Vec<_> = claimed
        .notifications
        .iter()
        .map(|n| n.notification_id.clone())
        .collect();
    assert_eq!(ids.as_slice(), std::slice::from_ref(&current));
    assert!(matches!(
        claimed.notifications[0].kind,
        LaneNotificationKind::Ready { .. }
    ));
    assert_eq!(state(&f, &legacy), "obsolete");
    assert_eq!(state(&f, &current), "pending");
}

#[test]
fn only_undecodable_notices_are_set_aside_even_without_a_claim() {
    let f = Fixture::new();
    ready(&f, 1, 1);
    let legacy = ready_id(&f, 1);
    make_legacy(&f, &legacy);

    assert_eq!(
        f.h().claim_lane_deliveries(request(100)).unwrap(),
        LaneClaimResult::Empty
    );
    assert_eq!(state(&f, &legacy), "obsolete");
    // The set-aside was committed: a repeated claim stays quiet, and the lease
    // was never taken, so a later notice is claimed right away.
    ready(&f, 2, 3);
    let claimed = claim(&f.h(), 101);
    assert_eq!(claimed.notifications.len(), 1);
    assert_eq!(claimed.notifications[0].notification_id, ready_id(&f, 2));
}

#[test]
fn undecodable_notices_beyond_one_page_do_not_hide_decodable_ones() {
    let f = Fixture::new();
    for n in 1..=(LANE_DELIVERY_PAGE_MAX as u32 + 1) {
        ready(&f, n, i64::from(n));
    }
    let last = LANE_DELIVERY_PAGE_MAX as u32 + 1;
    for n in 1..=LANE_DELIVERY_PAGE_MAX as u32 {
        make_legacy(&f, &ready_id(&f, n));
    }
    let claimed = claim(&f.h(), 100);
    assert_eq!(claimed.notifications.len(), 1);
    assert_eq!(claimed.notifications[0].notification_id, ready_id(&f, last));
}

#[test]
fn received_undecodable_notice_is_not_silently_dropped() {
    let f = Fixture::new();
    ready(&f, 1, 1);
    let legacy = ready_id(&f, 1);
    make_legacy(&f, &legacy);
    damage(&f, &legacy, "receipt_prompt_id='lane-notification:other'");
    let before = f.notices();
    assert_eq!(
        f.h().claim_lane_deliveries(request(100)).unwrap(),
        LaneClaimResult::Empty
    );
    f.assert_unchanged(&before, f.rowid(&legacy));
}

// Given: one readable Ready and seven of unknown kind or not matching their row
// When: their lead claims
// Then: only the readable one is claimed, and each of the others is retired as it is
#[test]
fn a_notice_of_unknown_kind_or_not_matching_its_row_is_set_aside() {
    type Damage = fn(&Fixture, &str);
    let cases: [Damage; 7] = [
        |f, id| damage(f, id, "event_kind='future_kind'"),
        |f, id| damage(f, id, "management_revision=2"),
        |f, id| damage(f, id, "payload=json_set(payload,'$.added',1)"),
        |f, id| {
            damage(f, id, "event_kind='failed'");
            rewrite(f, id, |notice| {
                notice.kind = LaneNotificationKind::Failed {
                    episode: String::new(),
                    revision: None,
                }
            });
        },
        |f, id| damage(f, id, "payload=X'00'"),
        |f, id| damage(f, id, "notification_id=X'01'"),
        |f, id| damage(f, id, "payload=CAST(X'FF' AS TEXT)"),
    ];
    let f = Fixture::new();
    let mut damaged = Vec::new();
    for (n, apply) in (1..).zip(cases) {
        ready(&f, n, i64::from(n));
        let id = ready_id(&f, n);
        damaged.push(f.rowid(&id));
        apply(&f, &id);
    }
    ready(&f, 8, 8);
    let before = f.notices();

    assert_eq!(ids(&claim(&f.h(), 100)), [ready_id(&f, 8)]);
    for rowid in &damaged {
        f.assert_only_retired(&before, *rowid);
    }
    let listed = issues(&f, "lead");
    assert_eq!(listed.len(), damaged.len());
    assert!(
        listed
            .iter()
            .all(|row| row.state == LaneNoticeState::Retired),
        "{listed:?}"
    );
}

// Given: a Ready with an unprovable receipt, then 21 accepted Readies whose ACK was lost
// When: their lead claims
// Then: none of them is claimed again; a proven receipt is acknowledged, one page a claim
#[test]
fn a_received_notice_is_not_claimed_again() {
    let f = Fixture::new();
    ready(&f, 1, 1);
    ready(&f, 2, 2);
    damage(
        &f,
        &ready_id(&f, 1),
        "receipt_prompt_id='lane-notification:other'",
    );
    let claimed = claim(&f.h(), 100);
    assert_eq!(ids(&claimed), [ready_id(&f, 2)]);
    let mut revision = f
        .h()
        .accept_lane_delivery(claimed.clone(), snapshot(), 101)
        .unwrap()
        .unwrap()
        .snapshot_revision;
    f.h().ack_lane_delivery(claimed, 102).unwrap();

    for n in 3..=23 {
        ready(&f, n, i64::from(n));
    }
    for (now, size) in [(200, LANE_DELIVERY_PAGE_MAX), (400, 1)] {
        let claimed = claim(&f.h(), now);
        assert_eq!(claimed.notifications.len(), size);
        let mut write = snapshot();
        write.expected_snapshot_revision = Some(revision);
        revision = f
            .h()
            .accept_lane_delivery(claimed, write, now + 1)
            .unwrap()
            .unwrap()
            .snapshot_revision;
    }
    // The ACKs are lost: every accepted notice is pending again with its receipt.
    let lost = "event_kind='ready' AND lane_id NOT IN ('lane-1','lane-2')";
    assert_eq!(
        f.sql()
            .execute(
                &format!("UPDATE lane_notifications SET state='pending' WHERE {lost}"),
                []
            )
            .unwrap(),
        21
    );
    enqueue(
        &f,
        3,
        "thread-3",
        "lead",
        LaneNotificationKind::InstructionsWithdrawn {
            withdrawn_instructions: 1,
            cause: WithdrawalCause::ManagementChange,
            change_revision: 1,
        },
    );

    for (now, acked) in [(600, 20), (601, 21)] {
        let mut request = request(now);
        request.allow_non_waking = false;
        assert_eq!(
            f.h().claim_lane_deliveries(request).unwrap(),
            LaneClaimResult::Empty
        );
        assert_eq!(
            f.count(&format!(
                "lane_notifications WHERE state='acked' AND {lost}"
            )),
            acked
        );
    }
    assert_eq!(
        f.count("lane_notifications WHERE state='pending' AND event_kind='instructions_withdrawn' AND claim_epoch IS NULL"),
        1
    );
    // Neither claim took a lease: the token is still the one whose ACK was lost.
    assert_eq!(lease_of(&f, "lead").as_deref(), Some("claim-400"));
}

// Given: an unreadable received notice that holds the receipt ID of a readable one
// When: their lead claims
// Then: the third notice is delivered, and neither of the two is touched
#[test]
fn a_held_receipt_id_does_not_block_the_other_notices() {
    let f = Fixture::new();
    for n in 1..=3 {
        ready(&f, n, i64::from(n));
    }
    let (a, b) = (ready_id(&f, 1), ready_id(&f, 2));
    damage(
        &f,
        &a,
        &format!("payload='not json', receipt_prompt_id='lane-notification:{b}'"),
    );
    let before = f.notices();

    let claimed = claim(&f.h(), 100);
    assert_eq!(ids(&claimed), [ready_id(&f, 3)]);
    f.h()
        .accept_lane_delivery(claimed.clone(), snapshot(), 101)
        .unwrap()
        .unwrap();
    f.h().ack_lane_delivery(claimed, 102).unwrap();
    f.assert_unchanged(&before, f.rowid(&a));
    f.assert_unchanged(&before, f.rowid(&b));
    let listed: Vec<_> = issues(&f, "lead")
        .into_iter()
        .map(|row| (row.lane_id.unwrap(), row.problem, row.receipt))
        .collect();
    assert_eq!(
        listed,
        [
            (
                "lane-1".to_owned(),
                LaneNoticeProblem::Unreadable,
                LaneNoticeReceipt::ReceivedUnproven
            ),
            (
                "lane-2".to_owned(),
                LaneNoticeProblem::ReceiptConflict,
                LaneNoticeReceipt::NotReceived
            ),
        ]
    );
}

// Given: readable rows among rows whose columns do not decode or do not name the row
// When: the inbox is paged and the destinations with pending notices are scanned
// Then: both pass over those rows and reach every readable one once
#[test]
fn inbox_and_destination_scans_skip_rows_whose_columns_do_not_decode() {
    let f = Fixture::new();
    for n in 1..=7 {
        ready(&f, n, i64::from(n));
    }
    let normal = [ready_id(&f, 1), ready_id(&f, 2)];
    damage(&f, &ready_id(&f, 3), "payload=X'00'");
    damage(&f, &ready_id(&f, 4), "notification_id=X'01'");
    damage(&f, &ready_id(&f, 5), "payload=CAST(X'FF' AS TEXT)");
    // Canonical payloads naming an ID before the row's, and another row's.
    rewrite(&f, &ready_id(&f, 6), |notice| {
        notice.notification_id = "a".into()
    });
    let other = normal[0].clone();
    rewrite(&f, &ready_id(&f, 7), |notice| {
        notice.notification_id = other
    });

    let mut after = String::new();
    let mut seen = Vec::new();
    let mut ended = false;
    for _ in 0..8 {
        let page = f.h().lane_inbox("lead".into(), after.clone()).unwrap();
        let Some(last) = page.last() else {
            ended = true;
            break;
        };
        after = last.notification_id.clone();
        seen.extend(page.into_iter().map(|n| n.notification_id));
    }
    assert!(ended, "the paging did not end");
    let mut expected = normal.to_vec();
    expected.sort();
    assert_eq!(seen, expected);

    ready(&f, 8, 8);
    damage(&f, &ready_id(&f, 8), "destination_thread_id=X'00'");
    let scan = |after: &str| {
        f.h()
            .pending_lane_delivery_destinations(after.into())
            .unwrap()
    };
    assert_eq!(scan(""), ["lead"]);
    // A page of destinations that cannot be read, all before the readable one.
    for k in 0..=20 {
        let n = 9 + k;
        ready(&f, n, i64::from(n));
        damage(
            &f,
            &ready_id(&f, n),
            &format!("destination_thread_id=CAST(X'61FF' AS TEXT)||'{k:02}'"),
        );
    }
    assert_eq!(scan(""), ["lead"]);
    assert!(scan("lead").is_empty());
}

// Given: a Ready calling itself an instruction although no ledger entry holds it
// When: its lead claims
// Then: the other Ready is claimed, and this one is retired as it is
#[test]
fn a_notice_calling_itself_an_instruction_without_a_ledger_entry_is_set_aside() {
    let f = Fixture::new();
    ready(&f, 1, 1);
    ready(&f, 2, 2);
    let id = ready_id(&f, 1);
    damage(&f, &id, "event_kind='instruction'");
    let before = f.notices();

    assert_eq!(ids(&claim(&f.h(), 100)), [ready_id(&f, 2)]);
    f.assert_only_retired(&before, f.rowid(&id));
    let listed = issues(&f, "lead");
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].problem, listed[0].state),
        (LaneNoticeProblem::Mismatch, LaneNoticeState::Retired)
    );
}

// Given: a notice whose revision column alone differs, a readable one of an earlier revision,
//        and one of an unknown kind that is all a finished root's thread has
// When: their destinations claim
// Then: the damaged ones are retired whatever their revision and kind, the stale one is kept,
//       and no lease is taken for retiring alone
#[test]
fn a_damaged_notice_is_retired_whatever_its_revision_or_wake_kind() {
    let f = Fixture::new();
    for n in 1..=3 {
        ready(&f, n, i64::from(n));
    }
    let (mismatched, stale) = (ready_id(&f, 1), ready_id(&f, 3));
    damage(&f, &mismatched, "management_revision=2");
    summarize(&f, 3);
    damage(&f, &stale, "management_revision=1");
    rewrite(&f, &stale, |notice| notice.management_revision = 1);
    f.lane(4, LanePolicy::Attached);
    enqueue(&f, 4, "lead", "thread-4", LaneNotificationKind::Milestone);
    let unknown: String = f
        .sql()
        .query_row(
            "SELECT notification_id FROM lane_notifications WHERE destination_thread_id='thread-4'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    damage(&f, &unknown, "event_kind='future_kind'");
    let before = f.notices();

    assert_eq!(ids(&claim(&f.h(), 100)), [ready_id(&f, 2)]);
    f.assert_only_retired(&before, f.rowid(&mismatched));
    f.assert_unchanged(&before, f.rowid(&stale));
    let listed: Vec<_> = issues(&f, "lead")
        .into_iter()
        .filter(|row| row.lane_id.as_deref() != Some("lane-4"))
        .map(|row| (row.problem, row.state))
        .collect();
    assert_eq!(
        listed,
        [
            (LaneNoticeProblem::Mismatch, LaneNoticeState::Retired),
            (LaneNoticeProblem::StaleRevision, LaneNoticeState::Pending),
        ]
    );

    let mut passive = thread_request(4, 0, 100);
    passive.allow_non_waking = false;
    assert_eq!(
        f.h().claim_lane_deliveries(passive.clone()).unwrap(),
        LaneClaimResult::Empty
    );
    f.assert_only_retired(&before, f.rowid(&unknown));
    assert_eq!(lease_of(&f, "thread-4"), None);
    assert_eq!(
        f.h().claim_lane_deliveries(passive).unwrap(),
        LaneClaimResult::Empty
    );
}

#[test]
fn inbox_listing_skips_undecodable_notices_and_keeps_paging() {
    let f = Fixture::new();
    let total = LANE_DELIVERY_PAGE_MAX as u32 + 1;
    for n in 1..=total {
        ready(&f, n, i64::from(n));
    }
    for n in 1..=LANE_DELIVERY_PAGE_MAX as u32 {
        make_legacy(&f, &ready_id(&f, n));
    }
    let page = f.h().lane_inbox("lead".into(), String::new()).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].notification_id, ready_id(&f, total));
}

#[test]
fn quarantined_ready_does_not_authorize_a_wake_for_working_reports() {
    let f = Fixture::new();
    ready(&f, 1, 1);
    let legacy = ready_id(&f, 1);
    make_legacy(&f, &legacy);
    f.lane(2, LanePolicy::Attached);
    f.h()
        .append_lane_report_with_delivery("lane-2".into(), 1, report(LaneStatus::Working), 2)
        .unwrap();
    let mut req = request(100);
    req.allow_non_waking = false;
    assert_eq!(
        f.h().claim_lane_deliveries(req).unwrap(),
        LaneClaimResult::Empty
    );
    assert_eq!(state(&f, &legacy), "obsolete");
    assert_eq!(
        f.sql()
            .query_row(
                "SELECT state FROM lane_notifications WHERE lane_id='lane-2'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
        "pending"
    );
}

#[test]
fn quarantine_respects_destination_epoch_stop_and_live_lease() {
    let f = Fixture::new();
    ready(&f, 1, 1);
    let legacy = ready_id(&f, 1);
    make_legacy(&f, &legacy);
    let mut stale = request(100);
    stale.expected_destination_epoch = 1;
    assert!(f.h().claim_lane_deliveries(stale).is_err());
    assert_eq!(state(&f, &legacy), "pending");
    f.sql()
        .execute(
            "INSERT INTO lane_delivery_destinations(thread_id,stopped) VALUES('lead',1)",
            [],
        )
        .unwrap();
    assert_eq!(
        f.h().claim_lane_deliveries(request(100)).unwrap(),
        LaneClaimResult::Stopped
    );
    assert_eq!(state(&f, &legacy), "pending");
    f.sql()
        .execute("UPDATE lane_delivery_destinations SET stopped=0,lease_until_ns=200 WHERE thread_id='lead'", [])
        .unwrap();
    assert_eq!(
        f.h().claim_lane_deliveries(request(100)).unwrap(),
        LaneClaimResult::Busy
    );
    assert_eq!(state(&f, &legacy), "pending");
}
