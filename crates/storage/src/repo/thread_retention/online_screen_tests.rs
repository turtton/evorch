//! The early hold of a protected family (`screen`): the online closure of a candidate whose
//! managing lead is still in use is held with the lead's protection, not with a budget.
use super::ledger_tests::vm_steps;
use super::*;

const SIDEBAR_REASONS: [&str; 3] = ["Pinned", "MemberNotArchived", "MemberNotDue"];

fn sidebar(id: &str, archived: bool) -> SidebarThread {
    SidebarThread {
        thread_id: id.into(),
        archived,
        archived_at_s: archived.then_some(0),
        pinned: false,
        updated_at_s: 0,
        created_at_s: 0,
        archive_revision: Some(1),
        pin_revision: Some(0),
    }
}
/// The tests below size their families against a 64-member closure limit, not the default.
fn limited() -> OnlineBudget {
    OnlineBudget {
        members: 64,
        ..OnlineBudget::default()
    }
}
fn sql(db: &Database, statements: &str) {
    db.conn.execute_batch(statements).unwrap();
}
fn thread_with_run(db: &Database, id: &str, run: &str) {
    sql(
        db,
        &format!(
            "INSERT INTO threads(thread_id,root_run_id,archived,created_at_ns,updated_at_ns,source) VALUES('{id}','{run}',1,0,0,'host');
             INSERT INTO thread_runs VALUES('{run}','{id}','{run}',0);
             INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns) VALUES('{run}','worker','w','{{}}','[]','done',1,0);"
        ),
    );
}
fn lane_of(db: &Database, lane: &str, thread: &str, lead: &str) {
    sql(
        db,
        &format!(
            "INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,request_hash,scope,lead_thread_id,policy,management_revision,management_projection_revision,brief_json,brief_revision,start_seed,root_run_id,generation,created_at_ns,updated_at_ns,last_activity_at_ns)
             VALUES('{lane}','{thread}','{lead}','rx','key-{lane}','hash','lane','{lead}','attached',1,0,'{{}}',1,'{{}}',NULL,0,0,0,0);
             INSERT INTO lane_closes(close_id,lane_id,verification_id,payload) VALUES('{lane}','{lane}','{lane}','{{}}');
             UPDATE lanes SET current_close_id='{lane}' WHERE lane_id='{lane}';"
        ),
    );
}
fn more_runs(db: &Database, thread: &str, extra: usize) {
    sql(
        db,
        &format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 WHERE {extra}>=1 UNION ALL SELECT i+1 FROM n WHERE i<{extra})
             INSERT INTO thread_runs SELECT printf('extra-%05d',i),'{thread}','ra',1 FROM n;"
        ),
    );
}
/// Seed `a` (root run `ra`) is a closed lane managed by lead `x` (root run `rx`), both
/// archived and due, and `a` has `extra` more runs. `expected` is `{a,x}/{ra,rx}`.
fn lane_family(extra: usize) -> (Database, OnlineRequest) {
    let (db, mut req) = fixture();
    thread_with_run(&db, "x", "rx");
    lane_of(&db, "lane", "a", "x");
    more_runs(&db, "a", extra);
    req.input.threads.push(sidebar("x", true));
    req.expected = OnlineClosure {
        threads: vec!["a".into(), "x".into()],
        runs: vec!["ra".into(), "rx".into()],
    };
    (db, req)
}
fn set_x(req: &mut OnlineRequest, change: impl FnOnce(&mut SidebarThread)) {
    change(
        req.input
            .threads
            .iter_mut()
            .find(|t| t.thread_id == "x")
            .unwrap(),
    );
}
fn plain(db: &Database, req: &OnlineRequest, budget: OnlineBudget) -> (OnlineOutcome, usize) {
    let (outcome, lines) = over_lines(|| db.retention_online_closure(&req.seed, budget).unwrap());
    (outcome, lines.len())
}
fn screened(db: &Database, req: &OnlineRequest, budget: OnlineBudget) -> (OnlineOutcome, usize) {
    let (outcome, lines) = over_lines(|| {
        db.retention_online_screened_closure(&req.seed, budget, &req.input, req.policy)
            .unwrap()
    });
    (outcome, lines.len())
}
fn hold(reason: &'static str, lines: usize) -> (OnlineOutcome, usize) {
    (OnlineOutcome::Hold(reason), lines)
}

#[test]
fn a_family_whose_lead_is_in_use_is_held_by_the_lead_whatever_its_size() {
    for extra in [100, 1_000] {
        let (db, mut req) = lane_family(extra);
        set_x(&mut req, |x| *x = sidebar("x", false));
        let budget = limited();
        assert_eq!(plain(&db, &req, budget), hold("ClosureMemberBudget", 1));
        assert_eq!(screened(&db, &req, budget), hold("MemberNotArchived", 0));
        assert!(db.tombstones().unwrap().is_empty());
        set_x(&mut req, |x| x.pinned = true);
        assert_eq!(screened(&db, &req, budget), hold("Pinned", 0));
    }
}

#[test]
fn the_screen_costs_the_same_for_any_family_size_and_little_beyond_the_closure() {
    let budget = limited();
    let measure = |extra: usize, lead_in_use: bool| {
        let (db, mut req) = lane_family(extra);
        set_x(&mut req, |x| *x = sidebar("x", !lead_in_use));
        // Warm the statement cache and the schema; the second run is the one measured.
        let _ = screened(&db, &req, budget);
        let _ = plain(&db, &req, budget);
        let mut with = None;
        let with_steps = vm_steps(&db, || with = Some(screened(&db, &req, budget)));
        let mut without = None;
        let without_steps = vm_steps(&db, || without = Some(plain(&db, &req, budget)));
        (with.unwrap(), with_steps, without.unwrap(), without_steps)
    };
    let (_, screened_100, _, plain_100) = measure(100, true);
    let (_, screened_1000, _, plain_1000) = measure(1_000, true);
    let (a0, e0_with, b0, e0_without) = measure(0, false);
    let (a100, e100_with, b100, e100_without) = measure(100, false);
    eprintln!(
        "VM steps (screened/plain): P100 {screened_100}/{plain_100}, P1000 \
         {screened_1000}/{plain_1000}, E0 {e0_with}/{e0_without}, E100 {e100_with}/{e100_without}"
    );
    assert_eq!(screened_100, screened_1000);
    assert!(screened_100 < plain_100);
    assert_eq!(a0, b0);
    assert_eq!(a100, b100);
    assert_eq!(e0_with - e0_without, e100_with - e100_without);
}

#[test]
fn what_the_screen_cannot_judge_is_left_to_the_closure() {
    // x stays in use, so every case below would be held by the lead if it were judged.
    for extra in [0, 100] {
        let cases: [(&str, &str); 5] = [
            (
                "cycle",
                "UPDATE threads SET parent_thread_id='x' WHERE thread_id='a';
                 UPDATE threads SET parent_thread_id='a' WHERE thread_id='x'",
            ),
            (
                "lead deleted",
                "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES('x','f',1)",
            ),
            (
                "seed deleted",
                "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES('a','f',1)",
            ),
            (
                "root run deleted",
                "INSERT INTO run_tombstones VALUES('ra','a','f')",
            ),
            ("lead outside the sidebar", ""),
        ];
        for (name, statement) in cases {
            let (db, mut req) = lane_family(extra);
            set_x(&mut req, |x| *x = sidebar("x", false));
            sql(&db, statement);
            if name == "lead outside the sidebar" {
                req.input.threads.retain(|t| t.thread_id != "x");
            }
            let budget = limited();
            let expected = plain(&db, &req, budget);
            assert_eq!(
                screened(&db, &req, budget),
                expected,
                "{name}, extra {extra}"
            );
            match name {
                "seed deleted" => assert_eq!(expected, hold("ThreadDeleted", 0)),
                // The unresolvable lineage and root run are met before the lead and before
                // any budget.
                "cycle" | "root run deleted" => {
                    assert_eq!(expected, hold("FamilyUnresolved", 0));
                }
                _ => assert!(
                    !SIDEBAR_REASONS
                        .iter()
                        .any(|r| expected.0 == OnlineOutcome::Hold(r))
                ),
            }
        }
    }
}

#[test]
fn the_screen_climbs_the_lineage_and_stops_where_its_limits_end() {
    // a -> parent p, which a closed lane managed by the unarchived lead x; p is due.
    let build = |extra: usize| {
        let (db, mut req) = fixture();
        thread_with_run(&db, "x", "rx");
        thread_with_run(&db, "p", "rp");
        sql(
            &db,
            "UPDATE threads SET parent_thread_id='p' WHERE thread_id='a'",
        );
        lane_of(&db, "lane", "p", "x");
        more_runs(&db, "a", extra);
        req.input.threads.push(sidebar("x", false));
        req.input.threads.push(sidebar("p", true));
        (db, req)
    };
    let (db, mut req) = build(100);
    let default = limited();
    assert_eq!(plain(&db, &req, default), hold("ClosureMemberBudget", 1));
    assert_eq!(screened(&db, &req, default), hold("MemberNotArchived", 0));
    let exact = OnlineBudget {
        members: 3,
        ..default
    };
    assert_eq!(screened(&db, &req, exact), hold("MemberNotArchived", 0));
    // A middle thread outside the sidebar is passed through to the lead.
    req.input.threads.retain(|t| t.thread_id != "p");
    assert_eq!(screened(&db, &req, default), hold("MemberNotArchived", 0));
    // Where a limit ends the climb, the closure gives its own answer.
    for (limits, reason) in [
        (
            OnlineBudget {
                members: 2,
                ..default
            },
            "ClosureMemberBudget",
        ),
        (
            OnlineBudget {
                edges: 3,
                ..default
            },
            "ClosureEdgeBudget",
        ),
        (
            OnlineBudget {
                side_effect_bytes: 0,
                ..default
            },
            "SideEffectByteBudget",
        ),
    ] {
        let expected = plain(&db, &req, limits);
        assert_eq!(expected, hold(reason, 1));
        assert_eq!(screened(&db, &req, limits), expected, "{reason}");
    }
}

#[test]
fn an_oversized_run_id_or_no_member_allowed_is_left_to_the_closure() {
    for extra in [0, 100] {
        let (db, mut req) = lane_family(extra);
        set_x(&mut req, |x| *x = sidebar("x", false));
        // Seed and lead fit in one byte; only the root run `ra` does not.
        for (limits, reason) in [
            (
                OnlineBudget {
                    side_effect_bytes: 1,
                    ..OnlineBudget::default()
                },
                "SideEffectByteBudget",
            ),
            (
                OnlineBudget {
                    members: 0,
                    ..OnlineBudget::default()
                },
                "ClosureMemberBudget",
            ),
        ] {
            assert_eq!(plain(&db, &req, limits), hold(reason, 1));
            assert_eq!(
                screened(&db, &req, limits),
                hold(reason, 1),
                "{reason}, extra {extra}"
            );
        }
    }
}

#[test]
fn a_due_family_is_confirmed_as_before_and_a_large_one_is_still_over_budget() {
    let (db, req) = lane_family(0);
    let budget = limited();
    let expected = (OnlineOutcome::Ready(req.expected.clone()), 0);
    assert_eq!(screened(&db, &req, budget), expected);
    assert_eq!(plain(&db, &req, budget), expected);
    assert!(matches!(
        confirm(&db.conn, &req, budget, &Fence::default()).unwrap(),
        OnlineOutcome::Confirmed(_)
    ));
    let tombstones = db.tombstones().unwrap();
    assert!(tombstones.contains_run("ra") && tombstones.contains_run("rx"));

    let (db, req) = lane_family(100);
    assert_eq!(plain(&db, &req, budget), hold("ClosureMemberBudget", 1));
    assert_eq!(screened(&db, &req, budget), hold("ClosureMemberBudget", 1));
}

#[test]
fn deadlines_legacy_archives_and_overflow_agree_with_the_sidebar_check() {
    let day = NANOS_PER_DAY / 1_000_000_000;
    type Change = Box<dyn Fn(&mut OnlineRequest)>;
    let cases: Vec<(&str, Change)> = vec![
        ("pinned", Box::new(|r| set_x(r, |x| x.pinned = true))),
        (
            "not archived",
            Box::new(|r| set_x(r, |x| *x = sidebar("x", false))),
        ),
        (
            "a second early",
            Box::new(|r| set_x(r, |x| x.archived_at_s = Some(1))),
        ),
        (
            "exactly due",
            Box::new(|r| set_x(r, |x| x.archived_at_s = Some(0))),
        ),
        (
            "negative time",
            Box::new(|r| set_x(r, |x| x.archived_at_s = Some(-1))),
        ),
        (
            "max time",
            Box::new(|r| set_x(r, |x| x.archived_at_s = Some(i64::MAX))),
        ),
        (
            "legacy immediate",
            Box::new(|r| set_x(r, |x| x.archived_at_s = None)),
        ),
        (
            "legacy by activity, recent",
            Box::new(move |r| {
                r.policy.legacy = LegacyArchivedPolicy::ByLastActivity;
                set_x(r, |x| {
                    x.archived_at_s = None;
                    x.updated_at_s = 7 * day;
                });
            }),
        ),
        (
            "period past u32",
            Box::new(|r| r.policy.archived_delete_after_days = u32::MAX),
        ),
        (
            "deletion disabled",
            Box::new(|r| r.policy.archived_delete_after_days = 0),
        ),
        (
            "now underflows",
            Box::new(|r| r.input.now_ns = i64::MIN + 1),
        ),
    ];
    for (name, change) in cases {
        let (db, mut req) = lane_family(0);
        change(&mut req);
        let budget = OnlineBudget::default();
        let prepared = db.retention_online_prepare(&req, budget).unwrap();
        let expected = match prepared {
            OnlineOutcome::Hold(reason) if SIDEBAR_REASONS.contains(&reason) => hold(reason, 0),
            _ => plain(&db, &req, budget),
        };
        assert_eq!(screened(&db, &req, budget), expected, "{name}");
    }
}
