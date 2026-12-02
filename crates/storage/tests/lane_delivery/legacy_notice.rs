//! A notice written by an older build that no longer decodes must not block the
//! decodable notices of the same destination.
use super::*;
use event_bus::lane::LaneNotificationKind;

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
    f.sql()
        .execute(
            "UPDATE lane_notifications SET receipt_prompt_id='lane-notification:other' WHERE notification_id=?1",
            [&legacy],
        )
        .unwrap();
    assert!(f.h().claim_lane_deliveries(request(100)).is_err());
    assert_eq!(state(&f, &legacy), "pending");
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
