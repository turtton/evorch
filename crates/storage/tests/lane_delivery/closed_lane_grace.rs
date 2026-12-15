//! An explicit lane close starts a grace period instead of archiving the lane: what the close
//! writes, how a clear ends it, the sweep's order, and what the close does to the lane's own PR.
use super::*;
use storage::pull_request_auto_fix::*;
use storage::pull_requests::*;

fn ready(f: &Fixture) {
    let mut ready = report(LaneStatus::Ready);
    ready.artifact_revision = None;
    f.h().append_lane_report("lane-1", 1, ready, 3).unwrap();
}

fn grace(f: &Fixture, lane: &str) -> (Option<i64>, Option<i64>) {
    f.sql()
        .query_row(
            "SELECT explicit_close_at_ns,close_archived_at_ns FROM lanes WHERE lane_id=?1",
            [lane],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

fn pending(f: &Fixture) -> Option<String> {
    f.db().pending_close_projection_after(None).unwrap()
}

fn pr_key() -> PullRequestKey {
    PullRequestKey::github("owner/repo", 7).unwrap()
}

/// A lane-1 thread linked to a PR with auto-fix pointed at it and a checks-failed notice waiting.
fn auto_fix_on_the_lane(f: &Fixture) {
    f.h()
        .link_pull_request(LinkPullRequest {
            thread_id: "thread-1".into(),
            key: pr_key(),
            expected_revision: 0,
            at_ns: 2,
        })
        .unwrap();
    let state = f.h().pr_auto_fix_state(pr_key()).unwrap();
    f.h()
        .update_pr_auto_fix_policy(PrPolicyUpdate {
            key: pr_key(),
            expected_policy_revision: state.policy_revision,
            expected_destination_thread_id: state.destination_thread_id,
            destination_thread_id: "thread-1".into(),
            link_revision: 1,
            action: PrPolicyAction::SetEnabled(true),
        })
        .unwrap();
    let policy_revision = f.h().pr_auto_fix_state(pr_key()).unwrap().policy_revision;
    let notice = f
        .h()
        .reserve_pr_notice(PrNoticeReservation {
            key: pr_key(),
            head_sha: format!("{:040x}", 1),
            mode: PrNoticeMode::Auto,
            destination_thread_id: "thread-1".into(),
            link_revision: 1,
            expected_policy_revision: policy_revision,
            success_seq: 1,
            auto_fix_enabled: true,
            now_ns: 5,
        })
        .unwrap();
    f.h()
        .ready_pr_notice(notice.notice_id, "failure facts".into())
        .unwrap();
}

fn checks_failed_state(f: &Fixture) -> String {
    f.sql()
        .query_row(
            "SELECT state FROM lane_notifications WHERE source_kind='pull_request_checks_failed'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

// Given: a lane with a Ready report
// When: it is closed explicitly, then cleared by a report, a brief and a user input
// Then: the close writes the grace start and no reason or projection, the history row has no
//       archive time, and every clear removes the start again
#[test]
fn an_explicit_close_starts_the_grace_and_every_clear_ends_it() {
    let f = Fixture::new();
    started(&f);
    ready(&f);
    let first = f.h().close_lane(close_now(&f)).unwrap();
    assert_eq!(grace(&f, "lane-1"), (Some(first.at_ns), None));
    assert_eq!(pending(&f), None);
    let reason: Option<i64> = f
        .sql()
        .query_row(
            "SELECT archive_at_ns FROM lane_closes WHERE close_id=?1",
            [&first.close_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reason, None, "the close history carries no archive reason");

    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Working), 4)
        .unwrap();
    assert_eq!(grace(&f, "lane-1"), (None, None), "a report clears it");

    let mut second_ready = report(LaneStatus::Ready);
    second_ready.summary = "second ready".into();
    f.h()
        .append_lane_report("lane-1", 1, second_ready, 5)
        .unwrap();
    let mut brief = f.db().lane("lane-1").unwrap().unwrap().brief;
    f.h().close_lane(close_now(&f)).unwrap();
    assert!(grace(&f, "lane-1").0.is_some());
    brief.objective = "revised".into();
    f.h().revise_lane_brief("lane-1", 1, brief, 7).unwrap();
    assert_eq!(
        grace(&f, "lane-1"),
        (None, None),
        "a brief revision clears it"
    );

    let mut ready_again = report(LaneStatus::Ready);
    ready_again.summary = "third ready".into();
    f.h()
        .append_lane_report("lane-1", 1, ready_again, 8)
        .unwrap();
    f.h().close_lane(close_now(&f)).unwrap();
    assert!(grace(&f, "lane-1").0.is_some());
    f.h()
        .accept_lane_user_input("lane-1".into(), user_receipt())
        .unwrap();
    assert_eq!(grace(&f, "lane-1"), (None, None), "a user input clears it");
    assert_eq!(
        pending(&f),
        None,
        "nothing was archived, so nothing to project"
    );
}

// Given: closed lanes whose grace started at different times, and one cleared and closed again
// When: the sweep decides archives
// Then: only a lane whose start is at or before the cutoff is due, they go oldest start first and
//       then by lane id, a decision is made once, the reason is the decision time, and a clear
//       after the archive asks for a projection that the grace never needed
#[test]
fn the_sweep_decides_due_lanes_oldest_first_and_a_clear_after_the_archive_asks_for_a_projection() {
    let f = Fixture::new();
    started(&f);
    ready(&f);
    f.lane(2, LanePolicy::Attached);
    f.lane(3, LanePolicy::Attached);
    f.sql()
        .execute_batch(
            "INSERT INTO lane_closes(close_id,lane_id,kind,payload) VALUES ('c2','lane-2','lead_closed','{}'),('c3','lane-3','lead_closed','{}');
             UPDATE lanes SET current_close_id='c3',explicit_close_at_ns=20 WHERE lane_id='lane-3';
             UPDATE lanes SET current_close_id='c2',explicit_close_at_ns=20 WHERE lane_id='lane-2';",
        )
        .unwrap();
    let first = f.h().close_lane(close_now(&f)).unwrap();
    assert_eq!(first.at_ns, 30);

    assert_eq!(f.h().archive_due_lane_close(19, 100).unwrap(), None);
    let decided: Vec<_> = (0..4)
        .filter_map(|n| f.h().archive_due_lane_close(30, 100 + n).unwrap())
        .collect();
    assert_eq!(decided, ["lane-2", "lane-3", "lane-1"]);
    assert_eq!(grace(&f, "lane-2"), (Some(20), Some(100)));
    assert_eq!(grace(&f, "lane-3"), (Some(20), Some(101)));
    assert_eq!(grace(&f, "lane-1"), (Some(30), Some(102)));
    let projection = f.db().close_projection("lane-1").unwrap().unwrap();
    assert_eq!(projection.archive_at_ns, Some(102));
    assert_eq!(pending(&f).as_deref(), Some("lane-1"));

    f.sql()
        .execute("UPDATE lanes SET close_projection_pending=0", [])
        .unwrap();
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Working), 40)
        .unwrap();
    assert_eq!(grace(&f, "lane-1"), (None, None));
    assert_eq!(
        pending(&f).as_deref(),
        Some("lane-1"),
        "an archived lane that is cleared must be unarchived by a projection"
    );
}

// Given: a lane thread that is the destination of its PR's auto-fix, with a checks-failed notice waiting
// When: the lane is closed explicitly
// Then: in that commit auto-fix stops for the lane, the notices end, the link is held out of the
//       monitored listing and reported as held, and a new notice cannot be reserved
#[test]
fn an_explicit_close_stops_the_lanes_own_pr_auto_fix_in_the_same_commit() {
    let f = Fixture::new();
    started(&f);
    auto_fix_on_the_lane(&f);
    ready(&f);
    assert_eq!(checks_failed_state(&f), "pending");
    assert_eq!(f.h().active_pull_request_links(0, 200).unwrap().len(), 1);

    f.h().close_lane(close_now(&f)).unwrap();

    let state = f.h().pr_auto_fix_state(pr_key()).unwrap();
    assert!(!state.enabled);
    assert_eq!(state.stop_reason.as_deref(), Some("lane_closed"));
    assert_eq!(state.destination_thread_id, None);
    assert_eq!(state.reserved, 0);
    assert_eq!(checks_failed_state(&f), "obsolete");
    assert!(f.h().active_pull_request_links(0, 200).unwrap().is_empty());
    let page = f.h().classified_pull_request_links(0, 200).unwrap();
    assert!(page.monitored.is_empty());
    assert!(page.held);
    let policy_revision = state.policy_revision;
    let rejected = f.h().reserve_pr_notice(PrNoticeReservation {
        key: pr_key(),
        head_sha: format!("{:040x}", 2),
        mode: PrNoticeMode::Auto,
        destination_thread_id: "thread-1".into(),
        link_revision: 1,
        expected_policy_revision: policy_revision,
        success_seq: 2,
        auto_fix_enabled: true,
        now_ns: 50,
    });
    assert!(matches!(
        rejected,
        Err(StorageError::PrAutoFix(
            PrAutoFixRejection::ClosedLaneDestination
        ))
    ));
}

// Given: a closed lane whose PR auto-fix the close stopped
// When: the close is cleared by a lane report
// Then: the link is monitored again, auto-fix stays off until it is enabled again, and enabling
//       it works
#[test]
fn clearing_the_close_brings_the_link_back_but_not_auto_fix() {
    let f = Fixture::new();
    started(&f);
    auto_fix_on_the_lane(&f);
    ready(&f);
    f.h().close_lane(close_now(&f)).unwrap();
    let stopped = f.h().pr_auto_fix_state(pr_key()).unwrap();
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Working), 60)
        .unwrap();

    let page = f.h().classified_pull_request_links(0, 200).unwrap();
    assert_eq!(page.monitored.len(), 1);
    assert!(!page.held);
    let now = f.h().pr_auto_fix_state(pr_key()).unwrap();
    assert!(!now.enabled);
    assert_eq!(now.policy_revision, stopped.policy_revision);

    let enabled = f
        .h()
        .update_pr_auto_fix_policy(PrPolicyUpdate {
            key: pr_key(),
            expected_policy_revision: now.policy_revision,
            expected_destination_thread_id: now.destination_thread_id,
            destination_thread_id: "thread-1".into(),
            link_revision: 1,
            action: PrPolicyAction::SetEnabled(true),
        })
        .unwrap();
    assert!(enabled.enabled);
}

// Given: a lane whose close already stopped its PR auto-fix
// When: the lane thread is archived afterwards
// Then: the archive policy finds nothing left to stop and the state is unchanged
#[test]
fn archiving_the_lane_after_the_close_changes_no_pr_state() {
    let f = Fixture::new();
    started(&f);
    auto_fix_on_the_lane(&f);
    ready(&f);
    f.h().close_lane(close_now(&f)).unwrap();
    let stopped = f.h().pr_auto_fix_state(pr_key()).unwrap();
    let notices = f.count("pr_notices");

    f.sql()
        .execute(
            "UPDATE threads SET archived=1 WHERE thread_id='thread-1'",
            [],
        )
        .unwrap();

    assert_eq!(f.h().pr_auto_fix_state(pr_key()).unwrap(), stopped);
    assert_eq!(stopped.stop_reason.as_deref(), Some("lane_closed"));
    assert_eq!(f.count("pr_notices"), notices);
}

// Given: a closed lane whose grace started, and a lane that is still open with the same PR setup
// When: the grace start is read for both
// Then: only the closed lane's link is held, and the open lane's link is monitored
#[test]
fn only_the_closed_lanes_link_is_held() {
    let f = Fixture::new();
    started(&f);
    f.lane(2, LanePolicy::Attached);
    for (thread, number) in [("thread-1", 7), ("thread-2", 8)] {
        f.h()
            .link_pull_request(LinkPullRequest {
                thread_id: thread.into(),
                key: PullRequestKey::github("owner/repo", number).unwrap(),
                expected_revision: 0,
                at_ns: 2,
            })
            .unwrap();
    }
    ready(&f);
    f.h().close_lane(close_now(&f)).unwrap();

    let page = f.h().classified_pull_request_links(0, 200).unwrap();
    assert!(page.held);
    assert_eq!(page.monitored.len(), 1);
    assert_eq!(page.monitored[0].thread_id, "thread-2");
}

// Given: 1,000 lanes closed and cleared twice each, and one lane left in its grace
// When: the due lane is looked up and decided
// Then: the partial index has one entry, the lookup uses it without scanning the lanes, and the
//       sweep picks that lane
#[test]
fn the_due_lookup_uses_the_partial_index_among_a_thousand_lanes() {
    let f = Fixture::new();
    let sql = f.sql();
    sql.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1000)
         INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,scope,
          lead_thread_id,policy,management_revision,brief_json,brief_revision,request_hash,start_seed,
          root_run_id,generation,created_at_ns,updated_at_ns,last_activity_at_ns)
         SELECT 'bulk-'||i,'bulk-'||i||'-thread','lead','lead-root','bulk-'||i,'lane','lead','attached',1,'{}',1,
          'fixture','seed','bulk-'||i||'-run',1,1,1,1 FROM n;",
    )
    .unwrap();
    for round in 0..2 {
        sql.execute_batch(&format!(
            "INSERT INTO lane_closes(close_id,lane_id,kind,payload)
               SELECT 'bulk-close-{round}-'||substr(lane_id,6),lane_id,'lead_closed','{{}}' FROM lanes WHERE lane_id LIKE 'bulk-%';
             UPDATE lanes SET current_close_id='bulk-close-{round}-'||substr(lane_id,6),explicit_close_at_ns={at}
               WHERE lane_id LIKE 'bulk-%';
             UPDATE lanes SET brief_revision=brief_revision+1 WHERE lane_id LIKE 'bulk-%';",
            at = 10 + round
        ))
        .unwrap();
    }
    sql.execute_batch(
        "INSERT INTO lane_closes(close_id,lane_id,kind,payload) VALUES ('the-close','bulk-500','lead_closed','{}');
         UPDATE lanes SET current_close_id='the-close',explicit_close_at_ns=50 WHERE lane_id='bulk-500';",
    )
    .unwrap();
    let in_index: i64 = sql
        .query_row(
            "SELECT COUNT(*) FROM lanes WHERE explicit_close_at_ns IS NOT NULL AND close_archived_at_ns IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(in_index, 1);
    let plan: Vec<String> = sql
        .prepare(
            "EXPLAIN QUERY PLAN SELECT lane_id FROM lanes
              WHERE explicit_close_at_ns IS NOT NULL AND close_archived_at_ns IS NULL AND explicit_close_at_ns <= ?1
                AND NOT EXISTS (SELECT 1 FROM thread_tombstones t WHERE t.thread_id=lanes.thread_id)
                AND NOT EXISTS (SELECT 1 FROM run_tombstones r WHERE r.run_id=lanes.root_run_id)
              ORDER BY explicit_close_at_ns, lane_id LIMIT 1",
        )
        .unwrap()
        .query_map([100], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan.iter().any(|d| d.contains("lane_close_archive_due")),
        "{plan:?}"
    );
    assert!(
        !plan.iter().any(|d| d.starts_with("SCAN lanes")),
        "{plan:?}"
    );

    assert_eq!(
        f.db().due_lane_close(100).unwrap().as_deref(),
        Some("bulk-500")
    );
    assert_eq!(
        f.h().archive_due_lane_close(100, 200).unwrap().as_deref(),
        Some("bulk-500")
    );
    assert_eq!(f.db().due_lane_close(100).unwrap(), None);
}
