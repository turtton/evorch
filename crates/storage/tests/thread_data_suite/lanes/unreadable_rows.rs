//! `lane_list` and the lenient lane reads when a lane row does not decode (#2002).

use super::*;

/// A lane whose `brief_json` is not JSON: the sort key still reads, the row does not decode.
fn break_row(f: &Fixture, lane_id: &str) {
    f.sql()
        .execute(
            "UPDATE lanes SET brief_json = 'not json' WHERE lane_id = ?1",
            [lane_id],
        )
        .unwrap();
}

/// A lane whose sort key is a REAL: the row has no place in the order.
fn unplace_row(f: &Fixture, lane_id: &str) {
    f.sql()
        .execute(
            "UPDATE lanes SET last_activity_at_ns = last_activity_at_ns + 0.5 WHERE lane_id = ?1",
            [lane_id],
        )
        .unwrap();
}

/// Lanes `lane-001`.. with activity `base - n`, so the listing order is the numbering.
fn lanes(f: &Fixture, count: u32) {
    for n in 1..=count {
        f.handle()
            .create_lane(new_lane(n, i64::from(1000 - n)))
            .unwrap();
    }
}

fn secret_shaped() -> String {
    format!("sk-{}", "abcdefghijklmnopqrstuvwxyz0123456789")
}

fn pages(handle: &StorageHandle, limit: usize) -> Vec<LaneListPage> {
    let mut out: Vec<LaneListPage> = Vec::new();
    let mut cursor = None;
    loop {
        let mut request = list_request(cursor);
        request.limit = limit;
        let page = handle.lane_list(request).unwrap();
        cursor = page.next_cursor.clone();
        out.push(page);
        if cursor.is_none() {
            return out;
        }
    }
}

fn listed(pages: &[LaneListPage]) -> Vec<String> {
    pages.iter().flat_map(ids).collect()
}

fn named(pages: &[LaneListPage]) -> Vec<String> {
    pages
        .iter()
        .flat_map(|page| page.unreadable_lanes.lane_ids.clone())
        .collect()
}

#[test]
fn undamaged_rows_read_as_before_and_a_page_without_damage_has_no_warning_key() {
    let f = Fixture::new();
    lanes(&f, 3);
    let db = f.database();
    let (lenient, warning) = db.managed_lanes_lenient("lead").unwrap();
    assert_eq!(lenient, db.managed_lanes("lead").unwrap());
    assert!(warning.is_empty());

    let page = f.handle().lane_list(list_request(None)).unwrap();
    assert!(page.unreadable_lanes.is_empty());
    assert!(
        serde_json::to_value(&page)
            .unwrap()
            .get("unreadable_lanes")
            .is_none()
    );
}

#[test]
fn a_row_that_does_not_decode_is_named_and_the_strict_read_still_fails() {
    let f = Fixture::new();
    lanes(&f, 3);
    break_row(&f, "lane-002");
    let db = f.database();

    let (lanes, warning) = db.managed_lanes_lenient("lead").unwrap();
    assert_eq!(
        lanes.iter().map(|l| l.lane_id.as_str()).collect::<Vec<_>>(),
        ["lane-001", "lane-003"]
    );
    assert_eq!(warning.lane_ids, ["lane-002"]);
    assert_eq!(warning.omitted, 0);
    assert!(db.managed_lanes("lead").unwrap_err().is_data_decode_error());
}

#[test]
fn only_four_rows_are_named_and_the_rest_are_counted() {
    let f = Fixture::new();
    lanes(&f, 8);
    for n in 1..=6 {
        break_row(&f, &format!("lane-{n:03}"));
    }
    let (lanes, warning) = f.database().managed_lanes_lenient("lead").unwrap();
    assert_eq!(lanes.len(), 2);
    assert_eq!(warning.lane_ids.len(), 4);
    assert_eq!(warning.omitted, 2);
}

#[test]
fn a_detached_lane_that_does_not_decode_is_named_by_the_detached_read() {
    let f = Fixture::new();
    for n in 1..=2 {
        let mut detached = new_lane(n, i64::from(n) * 10);
        detached.brief.report_policy = LanePolicy::Detached;
        f.handle().create_lane(detached).unwrap();
    }
    break_row(&f, "lane-001");
    let db = f.database();
    let (lanes, warning) = db.detached_lanes_for_lenient("lead").unwrap();
    assert_eq!(lanes.len(), 1);
    assert_eq!(lanes[0].lane_id, "lane-002");
    assert_eq!(warning.lane_ids, ["lane-001"]);
    assert!(db.detached_lanes_for("lead").is_err());
}

#[test]
fn a_database_failure_is_not_a_damaged_row() {
    let f = Fixture::new();
    lanes(&f, 3);
    f.sql()
        .execute_batch("ALTER TABLE lanes RENAME COLUMN brief_json TO x")
        .unwrap();
    let db = f.database();
    assert!(db.managed_lanes_lenient("lead").is_err());
    assert!(db.detached_lanes_for_lenient("lead").is_err());
    let err = f.handle().lane_list(list_request(None)).unwrap_err();
    assert!(!err.is_data_decode_error(), "{err:?}");
}

#[test]
fn a_page_names_the_row_it_leaves_out() {
    let f = Fixture::new();
    lanes(&f, 3);
    break_row(&f, "lane-002");
    let page = f.handle().lane_list(list_request(None)).unwrap();
    assert_eq!(ids(&page), ["lane-001", "lane-003"]);
    assert_eq!(page.unreadable_lanes.lane_ids, ["lane-002"]);
    assert!(!page.has_more);
}

#[test]
fn a_damaged_row_does_not_use_up_the_read_ahead_or_shift_the_cursor() {
    // Given: [A, Bad, C, D] listed two at a time.
    let f = Fixture::new();
    lanes(&f, 4);
    break_row(&f, "lane-002");
    let pages = pages(&f.handle(), 2);

    // Then: the page holds two lanes, the damaged one is reported where it sits.
    assert_eq!(pages.len(), 2);
    assert_eq!(ids(&pages[0]), ["lane-001", "lane-003"]);
    assert!(pages[0].has_more);
    assert_eq!(pages[0].unreadable_lanes.lane_ids, ["lane-002"]);
    assert_eq!(ids(&pages[1]), ["lane-004"]);
    assert!(pages[1].unreadable_lanes.is_empty());
}

#[test]
fn many_damaged_rows_in_front_read_further_instead_of_losing_a_lane() {
    // Three damaged rows come first: the read of two rows finds nothing to list.
    let f = Fixture::new();
    lanes(&f, 5);
    for n in 1..=3 {
        break_row(&f, &format!("lane-{n:03}"));
    }
    let pages = pages(&f.handle(), 1);
    assert_eq!(listed(&pages), ["lane-004", "lane-005"]);
    assert_eq!(
        named(&pages),
        ["lane-001", "lane-002", "lane-003"],
        "each reported once"
    );
}

#[test]
fn every_good_lane_appears_once_and_every_damaged_one_is_reported_once_across_pages() {
    let f = Fixture::new();
    lanes(&f, u32::try_from(LANE_LIST_PAGE_MAX + 5).unwrap());
    break_row(&f, "lane-003");
    break_row(&f, &format!("lane-{:03}", LANE_LIST_PAGE_MAX + 1));
    let pages = pages(&f.handle(), LANE_LIST_PAGE_MAX);

    let expected = (1..=LANE_LIST_PAGE_MAX + 5)
        .filter(|n| *n != 3 && *n != LANE_LIST_PAGE_MAX + 1)
        .map(|n| format!("lane-{n:03}"))
        .collect::<Vec<_>>();
    assert_eq!(listed(&pages), expected);
    let mut reported = named(&pages);
    reported.sort();
    assert_eq!(
        reported,
        [
            "lane-003".to_owned(),
            format!("lane-{:03}", LANE_LIST_PAGE_MAX + 1)
        ]
    );
    for page in &pages {
        assert!(page_bytes(page) <= LANE_LIST_PAGE_MAX_BYTES);
    }
}

#[test]
fn a_lane_that_goes_bad_after_the_first_page_is_named_on_its_own_page_without_a_stale_cursor() {
    let f = Fixture::new();
    lanes(&f, u32::try_from(LANE_LIST_PAGE_MAX + 5).unwrap());
    let handle = f.handle();
    let first = handle.lane_list(list_request(None)).unwrap();
    assert!(first.unreadable_lanes.is_empty());
    break_row(&f, &format!("lane-{:03}", LANE_LIST_PAGE_MAX + 4));

    let second = handle
        .lane_list(list_request(first.next_cursor.clone()))
        .unwrap();
    assert_eq!(
        ids(&second),
        [
            format!("lane-{:03}", LANE_LIST_PAGE_MAX + 1),
            format!("lane-{:03}", LANE_LIST_PAGE_MAX + 2),
            format!("lane-{:03}", LANE_LIST_PAGE_MAX + 3),
            format!("lane-{:03}", LANE_LIST_PAGE_MAX + 5),
        ]
    );
    assert_eq!(
        second.unreadable_lanes.lane_ids,
        [format!("lane-{:03}", LANE_LIST_PAGE_MAX + 4)]
    );
    assert!(!second.has_more);
}

#[test]
fn a_listing_of_only_damaged_rows_is_an_empty_page_with_a_bounded_warning() {
    let f = Fixture::new();
    lanes(&f, 25);
    for n in 1..=25 {
        break_row(&f, &format!("lane-{n:03}"));
    }
    let page = f.handle().lane_list(list_request(None)).unwrap();
    assert!(page.items.is_empty());
    assert_eq!(page.unreadable_lanes.lane_ids.len(), 4);
    assert_eq!(page.unreadable_lanes.omitted, 21);
    assert!(!page.has_more);
    assert!(page_bytes(&page) <= LANE_LIST_PAGE_MAX_BYTES);
}

#[test]
fn a_row_with_no_place_in_the_order_beyond_the_read_ahead_is_reported_once_on_the_first_page() {
    // lane-004 sorts last and has a REAL activity: the read of two rows never sees it.
    let f = Fixture::new();
    for (n, at) in [(1, 40), (2, 30), (3, 20), (4, 10)] {
        f.handle().create_lane(new_lane(n, at)).unwrap();
    }
    unplace_row(&f, "lane-004");
    let pages = pages(&f.handle(), 1);

    assert_eq!(listed(&pages), ["lane-001", "lane-002", "lane-003"]);
    assert_eq!(pages.len(), 3);
    assert_eq!(pages[0].unreadable_lanes.lane_ids, ["lane-004"]);
    assert!(pages[1].unreadable_lanes.is_empty());
    assert!(pages[2].unreadable_lanes.is_empty());
    assert!(!pages[2].has_more);
}

#[test]
fn a_row_with_no_place_in_the_order_inside_the_read_ahead_is_reported_once() {
    let f = Fixture::new();
    for (n, at) in [(1, 40), (2, 30), (3, 20), (4, 10)] {
        f.handle().create_lane(new_lane(n, at)).unwrap();
    }
    unplace_row(&f, "lane-002");
    let pages = pages(&f.handle(), 1);

    assert_eq!(listed(&pages), ["lane-001", "lane-003", "lane-004"]);
    assert_eq!(named(&pages), ["lane-002"]);
    assert_eq!(pages[0].unreadable_lanes.lane_ids, ["lane-002"]);
}

#[test]
fn a_read_that_sees_every_row_reports_the_row_with_no_place_once() {
    let f = Fixture::new();
    lanes(&f, 3);
    unplace_row(&f, "lane-002");
    let pages = pages(&f.handle(), LANE_LIST_PAGE_MAX);
    assert_eq!(pages.len(), 1);
    assert_eq!(ids(&pages[0]), ["lane-001", "lane-003"]);
    assert_eq!(pages[0].unreadable_lanes.lane_ids, ["lane-002"]);
    assert!(!pages[0].has_more);
}

#[test]
fn rows_with_no_place_in_the_order_are_named_the_same_whatever_the_limit() {
    let f = Fixture::new();
    lanes(&f, 12);
    for n in [2, 7, 12] {
        unplace_row(&f, &format!("lane-{n:03}"));
    }
    let first = |limit: usize| {
        let mut request = list_request(None);
        request.limit = limit;
        f.handle().lane_list(request).unwrap().unreadable_lanes
    };
    let expected = ["lane-002", "lane-007", "lane-012"];
    for limit in [1, 3, 5, LANE_LIST_PAGE_MAX] {
        assert_eq!(first(limit).lane_ids, expected, "limit {limit}");
    }
}

#[test]
fn an_id_that_looks_like_a_secret_is_counted_never_named() {
    // Given: a lane whose id is secret-shaped (it was written before the guard existed, or
    // by another build) and another damaged lane with a plain id; both rows do not decode.
    let f = Fixture::new();
    lanes(&f, 2);
    f.handle()
        .create_lane(NewLane {
            lane_id: secret_shaped(),
            ..new_lane(9, 50)
        })
        .unwrap();
    break_row(&f, &secret_shaped());
    break_row(&f, "lane-001");

    let (_, warning) = f.database().managed_lanes_lenient("lead").unwrap();
    assert_eq!(warning.lane_ids, ["lane-001"]);
    assert_eq!(warning.omitted, 1);

    let page = f.handle().lane_list(list_request(None)).unwrap();
    assert_eq!(page.unreadable_lanes.lane_ids, ["lane-001"]);
    assert_eq!(page.unreadable_lanes.omitted, 1);
    assert_eq!(ids(&page), ["lane-002"]);
    let wire = serde_json::to_string(&page).unwrap();
    assert!(!wire.contains(&secret_shaped()));
}
