//! The per-lane attention read model (`lead_attention_groups`, `lane_attention_group`): every
//! source of a lane is isolated, the facts are taken before the cut, one page is one snapshot,
//! and a walk over a lead's lanes reaches each lane exactly once. All state is written through
//! the real ledger paths; only the damage is injected with SQL.
use super::*;
use storage::lane_control::LaneAttentionSource as Source;
use storage::lane_management::*;

fn keep(item: &LaneAttentionItem) -> Option<LaneAttentionItem> {
    Some(item.clone())
}
fn page(f: &Fixture, after: Option<&str>) -> LeadAttentionRead<LaneAttentionItem> {
    f.db().lead_attention_groups("lead", after, &keep).unwrap()
}
fn group(f: &Fixture, lane: &str) -> LaneAttentionGroup<LaneAttentionItem> {
    f.db().lane_attention_group(lane, &keep).unwrap().unwrap()
}
fn kinds(group: &LaneAttentionGroup<LaneAttentionItem>) -> Vec<&'static str> {
    group
        .items
        .iter()
        .map(|item| match &item.kind {
            LaneAttentionKind::QuestionPending { .. } => "question",
            LaneAttentionKind::Blocked { .. } => "blocked",
            LaneAttentionKind::Failed { .. } => "failed",
            LaneAttentionKind::RestoreFailed { .. } => "restore_failed",
            LaneAttentionKind::ReadyUnclosed { .. } => "ready_unclosed",
            LaneAttentionKind::QuestionCapacityBlocked { .. } => "capacity",
            LaneAttentionKind::WakeSuppressed { .. } => "wake_suppressed",
            LaneAttentionKind::StopPending { .. } => "stop_pending",
            LaneAttentionKind::Stall { .. } => "stall",
        })
        .collect()
}
fn sources(group: &LaneAttentionGroup<LaneAttentionItem>) -> Vec<Source> {
    group.unreadable.iter().copied().collect()
}
fn manage_lane(f: &Fixture, revision: u64, action: LaneManagementAction) {
    f.h()
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: format!("manage-{revision}"),
                lane_id: "lane-1".into(),
                expected_management_revision: revision,
                action,
            },
            LaneManagementActor::User,
            None,
            40,
        )
        .unwrap();
}
fn ask(f: &Fixture, lane: u32, questions: std::ops::Range<u32>) {
    for q in questions {
        f.create(lane, q, LaneDeliveryBinding::Bound);
    }
}
/// Replaces the stall payload. The update trigger reads the old and the new JSON, so the row is
/// deleted and written again.
fn break_stall(f: &Fixture, payload: &str) {
    let conn = f.sql();
    let row: (String, String, u64, u64) = conn
        .query_row(
            "SELECT episode_id,lane_id,management_revision,progress_epoch FROM lane_stall_episodes",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    conn.execute("DELETE FROM lane_stall_episodes", []).unwrap();
    conn.execute(
        "INSERT INTO lane_stall_episodes(episode_id,lane_id,management_revision,progress_epoch,payload) \
         VALUES (?1,?2,?3,?4,?5)",
        rusqlite::params![row.0, row.1, row.2, row.3, payload],
    )
    .unwrap();
}
fn break_route(f: &Fixture, lane: u32, q: u32) {
    f.sql()
        .execute(
            "UPDATE lane_question_routes SET payload='{}' WHERE question_id=?1",
            [question(lane, q).id],
        )
        .unwrap();
}
fn break_latest_report(f: &Fixture, lane_id: &str) {
    f.sql()
        .execute_batch(&format!(
            "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,\
                 summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) \
             SELECT lane_id,latest_report_seq+1,management_revision,brief_revision,'working','s',\
                 'not json',0,'[]','lane_agent',4 FROM lanes WHERE lane_id='{lane_id}';
             UPDATE lanes SET latest_report_seq=latest_report_seq+1 WHERE lane_id='{lane_id}';"
        ))
        .unwrap();
}
/// An active recovery episode of `destination` that a Stop can hold notices behind.
fn recovery_episode(f: &Fixture, destination: &str, last_attempt: &str) {
    f.sql()
        .execute(
            "INSERT INTO lane_recovery_episodes(episode_id,destination_thread_id,saved_root_run_id,\
             stable_recovery_target,attempts,last_attempt_at_ns,state,revision) \
             VALUES (?1,?2,'lead-root','target',1,?3,'retryable',1)",
            rusqlite::params![format!("episode-{destination}"), destination, last_attempt],
        )
        .unwrap();
}
fn stop(f: &Fixture, destination: &str) {
    let epoch = f
        .h()
        .lane_delivery_destination(destination.into())
        .unwrap()
        .map_or(0, |d| d.epoch);
    f.h()
        .bind_lane_delivery_destination(
            destination.into(),
            epoch,
            super::owner(),
            LaneDestinationAction::Stop,
        )
        .unwrap();
}

// Given: a Ready of the lane's current management, with and without a verification, a newer
//   report, and a request revision the verification did not see
// When: the lane's readiness is derived from the records already read
// Then: it is the review state exactly while the verification's target is the lane's target now
#[test]
fn readiness_follows_the_verification_target_exactly() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 4)
        .unwrap();
    assert_eq!(
        group(&f, "lane-1").readiness,
        Some(LaneReadyState::Unreviewed)
    );
    let begun = begin(&f, 1);
    f.h().begin_lane_verification(begun.clone()).unwrap();
    assert_eq!(
        f.h().lane_verification_target("lane-1".into()).unwrap(),
        begun.target
    );
    assert_eq!(
        group(&f, "lane-1").readiness,
        Some(LaneReadyState::ReviewInProgress)
    );
    f.sql()
        .execute("UPDATE lanes SET request_revision=request_revision+1", [])
        .unwrap();
    assert_ne!(
        f.h().lane_verification_target("lane-1".into()).unwrap(),
        begun.target
    );
    assert_eq!(
        group(&f, "lane-1").readiness,
        Some(LaneReadyState::Unreviewed)
    );
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Working), 5)
        .unwrap();
    assert!(f.h().lane_verification_target("lane-1".into()).is_err());
    assert_eq!(group(&f, "lane-1").readiness, None);
}

// Given: a Ready with a valid verification, and a database failure in a statement of the
//   readiness derivation
// When: attention is derived through every path
// Then: each fails; none reads "no evidence" or "unreviewed"
#[test]
fn a_database_failure_while_deriving_readiness_is_an_error_not_an_answer() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 4)
        .unwrap();
    f.h().begin_lane_verification(begin(&f, 1)).unwrap();
    f.sql()
        .execute_batch("ALTER TABLE lanes RENAME COLUMN request_revision TO request_revision_x")
        .unwrap();
    assert!(f.db().lead_attention_groups("lead", None, &keep).is_err());
    assert!(f.db().lane_attention_group("lane-1", &keep).is_err());
    assert!(f.h().lane_attention(filter(), None, 20).is_err());
}

// Given: a lane with a healthy question, a damaged stall payload and an unreadable report
// When: its group is read
// Then: the question is listed and both damaged sources are named; the strict list still fails
#[test]
fn a_damaged_source_is_named_and_the_healthy_ones_are_still_listed() {
    let f = Fixture::new();
    let owner = started(&f);
    f.h().upsert_run_context(&snapshot().record).unwrap();
    f.h().forward_lane_question(child_question(&f)).unwrap();
    f.h().observe_lane_stall(observation(&f, &owner)).unwrap();
    break_stall(&f, r#"{"a":1}"#);
    break_latest_report(&f, "lane-1");
    let g = group(&f, "lane-1");
    assert_eq!(kinds(&g), ["question"]);
    assert_eq!(sources(&g), [Source::Report, Source::Stall]);
    assert!(f.h().lane_attention(filter(), None, 20).is_err());
    assert_eq!(page(&f, None).groups, vec![g]);

    // A payload that is not JSON at all is no longer an SQL error for every lane.
    break_stall(&f, "not json");
    let g = group(&f, "lane-1");
    assert_eq!(kinds(&g), ["question"]);
    assert_eq!(sources(&g), [Source::Report, Source::Stall]);
    assert!(f.h().lane_attention(filter(), None, 20).is_err());
}

// Given: 2 damaged question routes before 15 healthy ones, then one more healthy question
// When: the group is read
// Then: a damaged row does not use the 16-item budget: 16 items and nothing more, then more
#[test]
fn damaged_and_rejected_questions_do_not_use_the_item_budget() {
    let f = Fixture::new();
    started(&f);
    ask(&f, 1, 0..17);
    break_route(&f, 1, 0);
    break_route(&f, 1, 1);
    let g = group(&f, "lane-1");
    assert_eq!(g.items.len(), 15);
    assert!(!g.more);
    assert_eq!(sources(&g), [Source::Questions]);

    ask(&f, 1, 17..18);
    let g = group(&f, "lane-1");
    assert_eq!((g.items.len(), g.more), (16, false));
    ask(&f, 1, 18..19);
    let g = group(&f, "lane-1");
    assert_eq!((g.items.len(), g.more), (16, true));

    // A converter that rejects one question: that row uses no budget either.
    let target = question(1, 5).id;
    let reject = move |item: &LaneAttentionItem| match &item.kind {
        LaneAttentionKind::QuestionPending { question_id, .. } if *question_id == target => None,
        _ => Some(item.clone()),
    };
    let g = f
        .db()
        .lane_attention_group("lane-1", &reject)
        .unwrap()
        .unwrap();
    assert_eq!((g.items.len(), g.more), (16, false));
    assert_eq!(sources(&g), [Source::Questions]);
}

// Given: 70 lanes, each with a wake guard that does not decode
// When: a lead's lanes are walked
// Then: there is no error across both pages, and every group names the damaged source
#[test]
fn a_walk_over_damaged_lanes_has_no_error() {
    let f = Fixture::new();
    for n in 1..=70 {
        f.lane(n, LanePolicy::Attached);
    }
    f.sql()
        .execute("UPDATE lanes SET wake_guard_json='nope'", [])
        .unwrap();
    let first = page(&f, None);
    assert_eq!(first.groups.len(), 64);
    let second = page(&f, first.next_after.as_deref());
    assert_eq!(second.groups.len(), 6);
    assert!(second.next_after.is_none());
    for g in first.groups.iter().chain(&second.groups) {
        assert_eq!(sources(g), [Source::WakeGuard], "{}", g.lane_id);
    }
}

// Given: one lane whose record does not decode, next to a healthy one
// When: the lead's groups are read
// Then: the broken lane is a group without items that names the lane record, with its revision
#[test]
fn an_undecodable_lane_record_is_one_group_and_hides_no_other_lane() {
    let f = Fixture::new();
    started(&f);
    f.lane(2, LanePolicy::Attached);
    f.h()
        .append_lane_report("lane-2", 1, report(LaneStatus::Blocked), 5)
        .unwrap();
    f.sql()
        .execute(
            "UPDATE lanes SET brief_json='not json' WHERE lane_id='lane-1'",
            [],
        )
        .unwrap();
    let read = page(&f, None);
    let (broken, healthy) = (&read.groups[0], &read.groups[1]);
    assert_eq!(broken.lane_id, "lane-1");
    assert_eq!(
        (
            broken.items.len(),
            sources(broken),
            broken.management_revision
        ),
        (0, vec![Source::Lane], Some(1))
    );
    assert_eq!(kinds(healthy), ["blocked"]);
    assert!(healthy.unreadable.is_empty());
}

// Given: a missing table of a source (a database failure, not damaged data)
// When: groups are read
// Then: the failure propagates
#[test]
fn a_database_failure_in_a_source_propagates() {
    let f = Fixture::new();
    started(&f);
    f.sql()
        .execute_batch("ALTER TABLE lane_stall_episodes RENAME TO lane_stall_episodes_x")
        .unwrap();
    assert!(f.db().lead_attention_groups("lead", None, &keep).is_err());
    assert!(f.db().lane_attention_group("lane-1", &keep).is_err());
}

// Given: a stopped lead with an active recovery whose record is damaged
// When: the group is read
// Then: the Stop is kept (derived from the destination row alone), no RestoreFailed is listed
//   for it, and Delivery is named
#[test]
fn a_damaged_recovery_episode_does_not_hide_the_stop() {
    let f = Fixture::new();
    started(&f);
    stop(&f, "lead");
    recovery_episode(&f, "lead", "x");
    let g = group(&f, "lane-1");
    assert_eq!(kinds(&g), ["stop_pending"]);
    assert_eq!(sources(&g), [Source::Delivery]);
    assert_eq!(g.stop_pending, Some(0));

    // The same episode, healthy: both items.
    f.sql()
        .execute("UPDATE lane_recovery_episodes SET last_attempt_at_ns=5", [])
        .unwrap();
    let g = group(&f, "lane-1");
    let mut found = kinds(&g);
    found.sort_unstable();
    assert_eq!(found, ["restore_failed", "stop_pending"]);
    assert!(g.unreadable.is_empty());
}

// Given: more candidates than a group lists, the Ready sorting after all of them
// When: the group is read
// Then: its readiness is still derived, before the cut
#[test]
fn readiness_is_a_fact_of_all_candidates_not_of_the_listed_ones() {
    let f = Fixture::new();
    started(&f);
    ask(&f, 1, 0..17);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 0)
        .unwrap();
    let g = group(&f, "lane-1");
    assert_eq!((g.items.len(), g.more), (16, true));
    assert!(!kinds(&g).contains(&"ready_unclosed"));
    assert_eq!(g.readiness, Some(LaneReadyState::Unreviewed));
}

// Given: a lane stopped at its own thread only, at the lead only, and at both, with notices held
// When: the group is read
// Then: the held count is that of the lead destination only; both Stops stay listed
#[test]
fn the_held_count_is_that_of_the_lead_destination_only() {
    let f = Fixture::new();
    started(&f);
    // A report is progress and would resolve a recovery, so notices are held first.
    for _ in 0..3 {
        f.h()
            .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Working), 6)
            .unwrap();
    }
    // Only the lane's own thread is stopped.
    recovery_episode(&f, "thread-1", "5");
    stop(&f, "thread-1");
    let g = group(&f, "lane-1");
    let mut found = kinds(&g);
    found.sort_unstable();
    assert_eq!(found, ["restore_failed", "stop_pending"]);
    assert_eq!(g.stop_pending, None);

    // The lead is stopped as well, with the notices held for the lane.
    stop(&f, "lead");
    let held: u64 = f
        .sql()
        .query_row(
            "SELECT COUNT(*) FROM lane_notifications \
             WHERE lane_id='lane-1' AND destination_thread_id='lead' AND state='pending'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(held > 0);
    let g = group(&f, "lane-1");
    assert_eq!(g.stop_pending, Some(held));
    let stops = g
        .items
        .iter()
        .filter(|i| matches!(i.kind, LaneAttentionKind::StopPending { .. }))
        .count();
    assert_eq!(stops, 2);
}

// Given: a read snapshot that has read the lane, and a commit through another connection
// When: the group, report, close and destination are read inside the snapshot
// Then: they are the state before the commit, the nested group read does not fail, and the
//   state after the snapshot is the new one
#[test]
fn a_snapshot_keeps_one_commit_across_every_read() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 4)
        .unwrap();
    let db = f.db();
    db.read_snapshot(|db| {
        let before = db.lane("lane-1")?.unwrap();
        manage_lane(&f, 1, LaneManagementAction::Detach);
        let g = db.lane_attention_group("lane-1", &keep)?.unwrap();
        assert_eq!(g.management_revision, Some(before.management_revision));
        assert_eq!(kinds(&g), ["ready_unclosed"]);
        assert!(
            db.lane_current_report_isolated("lane-1")?
                .unwrap()
                .is_some()
        );
        assert!(db.current_lane_close("lane-1")?.is_none());
        assert!(db.lane_delivery_destination("lead")?.is_none());
        Ok(())
    })
    .unwrap();
    assert!(
        f.db()
            .lane_attention_group("lane-1", &keep)
            .unwrap()
            .is_none()
    );
}

// Given: a snapshot that listed a lane under management m, then a policy change (m+1) and a new
//   report under m+1 committed through another connection
// When: the lane's current report and close are read inside the snapshot
// Then: they are those of m; a record of m is never paired with the report of m+1
#[test]
fn a_listing_never_pairs_a_relation_with_a_report_of_another_commit() {
    let f = Fixture::new();
    started(&f);
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Working), 4)
        .unwrap();
    f.db()
        .read_snapshot(|db| {
            let (managed, _) = db.managed_lanes_lenient("lead")?;
            assert_eq!(managed[0].management_revision, 1);
            manage_lane(
                &f,
                1,
                LaneManagementAction::SetPolicy {
                    policy: ManagedLanePolicy::Summary,
                },
            );
            f.h()
                .append_lane_report("lane-1", 2, report(LaneStatus::Ready), 9)
                .unwrap();
            let report = db.lane_current_report_isolated("lane-1")?.unwrap().unwrap();
            assert_eq!((report.report_seq, report.management_revision), (1, 1));
            assert!(db.current_lane_close("lane-1")?.is_none());
            assert_eq!(db.lane_finders("lane-1")?, ["lead".to_owned()]);
            Ok(())
        })
        .unwrap();
    let report = f
        .db()
        .lane_current_report_isolated("lane-1")
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!((report.report_seq, report.management_revision), (2, 2));
}

// Given: 130 empty lanes
// When: the lead is walked from the first page
// Then: pages of 64, 64 and 2 groups, every lane exactly once, the last without a cursor
#[test]
fn a_walk_reaches_each_lane_exactly_once() {
    let f = Fixture::new();
    for n in 1..=130 {
        f.lane(n, LanePolicy::Attached);
    }
    let mut seen = Vec::new();
    let mut sizes = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let read = page(&f, after.as_deref());
        sizes.push(read.groups.len());
        seen.extend(read.groups.iter().map(|g| g.lane_id.clone()));
        after = read.next_after;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(sizes, [64, 64, 2]);
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 130);
    assert_eq!(seen, sorted, "lanes are walked in id order");
}

// Given: 12 lanes with 10 items each
// When: the lead is walked
// Then: every page but the last lists 16 to 31 items, and the walk is complete without repeats
#[test]
fn a_page_stops_once_it_lists_enough_items_and_the_walk_stays_complete() {
    let f = Fixture::new();
    for n in 1..=12 {
        f.lane(n, LanePolicy::Attached);
        ask(&f, n, 0..10);
    }
    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let read = page(&f, after.as_deref());
        let items: usize = read.groups.iter().map(|g| g.items.len()).sum();
        after = read.next_after;
        if after.is_some() {
            assert!((16..=31).contains(&items), "{items}");
        }
        assert!(read.groups.len() <= 64);
        seen.extend(read.groups.iter().map(|g| g.lane_id.clone()));
        if after.is_none() {
            break;
        }
    }
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!((sorted.len(), seen.len()), (12, 12));
}

// Given: a lane with more than 16 items, then an empty lane
// When: the lead is walked, and a lane is detached between the pages
// Then: the full lane alone fills page 1; the next page starts after it; a detached lane is absent
#[test]
fn a_full_lane_fills_a_page_and_a_detached_lane_is_absent_later() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.lane(2, LanePolicy::Attached);
    f.lane(3, LanePolicy::Attached);
    ask(&f, 1, 0..20);
    let first = page(&f, None);
    assert_eq!(first.groups.len(), 1);
    assert_eq!(
        (first.groups[0].items.len(), first.groups[0].more),
        (16, true)
    );
    assert_eq!(first.next_after.as_deref(), Some("lane-1"));
    f.h()
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: "detach-2".into(),
                lane_id: "lane-2".into(),
                expected_management_revision: 1,
                action: LaneManagementAction::Detach,
            },
            LaneManagementActor::User,
            None,
            40,
        )
        .unwrap();
    let second = page(&f, first.next_after.as_deref());
    let lanes: Vec<_> = second.groups.iter().map(|g| g.lane_id.as_str()).collect();
    assert_eq!(lanes, ["lane-3"]);
    assert!(second.next_after.is_none());
}
