//! The budgeted usage-ledger reads of the online closure (`online_ledger.rs`).
use super::super::online_ledger::{OBSERVED, Observed};
use super::*;

/// A budget that none of the fixtures reaches.
fn big() -> OnlineBudget {
    OnlineBudget {
        ledger_scan_rows: 10_000_000,
        edges: 1_000_000,
        members: 256,
        side_effect_bytes: 64 * 1024 * 1024,
        ..Default::default()
    }
}

enum Got {
    Ready(OnlineClosure),
    Hold(&'static str),
    Over(Box<Over>),
}
impl Got {
    fn reason(&self) -> Option<&'static str> {
        match self {
            Got::Ready(_) => None,
            Got::Hold(reason) => Some(reason),
            Got::Over(over) => Some(over.reason),
        }
    }
    fn ready(self) -> OnlineClosure {
        match self {
            Got::Ready(closure) => closure,
            other => panic!("not ready: {:?}", other.reason()),
        }
    }
    fn over(self) -> Box<Over> {
        match self {
            Got::Over(over) => over,
            other => panic!("not over: {:?}", other.reason()),
        }
    }
}
fn got(db: &Database, seed: &str, budget: OnlineBudget) -> Got {
    OBSERVED.with(|log| log.borrow_mut().clear());
    match closure(&db.conn, seed, budget) {
        Ok(closure) => Got::Ready(closure),
        Err(Error::Hold(reason)) => Got::Hold(reason),
        Err(Error::Over(over)) => Got::Over(over),
        Err(Error::Storage(error)) => panic!("{error}"),
    }
}
fn observed() -> Vec<Observed> {
    OBSERVED.with(|log| log.borrow().clone())
}
fn count(over: &Over, table: &str, key: &str) -> u64 {
    over.tally
        .iter()
        .find(|(t, k, _)| *t == table && *k == key)
        .map_or(0, |(_, _, n)| *n)
}
fn limit_used(over: &Over) -> (u64, u64) {
    match over.measure {
        Measure::Count { limit, used, .. } => (limit, used),
        Measure::Decision { .. } => panic!("decision"),
    }
}

/// The family the unbudgeted relations give: the unchanged `expand_node` over every
/// statement without any budget. `None` is an unresolvable family.
fn reference(conn: &Connection, seed: &str) -> Option<OnlineClosure> {
    let mut threads = BTreeSet::from([seed.to_owned()]);
    let mut runs = BTreeSet::new();
    let mut queue = VecDeque::from([(NodeKind::Thread, seed.to_owned())]);
    while let Some((kind, id)) = queue.pop_front() {
        let mut edges = 0;
        let mut unresolved = false;
        expand_node(
            conn,
            kind,
            &id,
            Position::default(),
            &mut edges,
            u64::MAX,
            &mut |neighbor| {
                match neighbor {
                    Neighbor::Gone(_) => {
                        unresolved = true;
                        return Ok(false);
                    }
                    Neighbor::Thread(t) => {
                        if threads.insert(t.clone()) {
                            queue.push_back((NodeKind::Thread, t));
                        }
                    }
                    Neighbor::Run(r) => {
                        if runs.insert(r.clone()) {
                            queue.push_back((NodeKind::Run, r));
                        }
                    }
                }
                Ok(true)
            },
        )
        .unwrap();
        if unresolved {
            return None;
        }
    }
    Some(OnlineClosure {
        threads: threads.into_iter().collect(),
        runs: runs.into_iter().collect(),
    })
}

/// The same hold at the writer's confirmation: nothing is tombstoned and no seal was asked
/// for.
fn held_without_a_seal(db: &Database, seed: &str, budget: OnlineBudget, reason: &'static str) {
    let (_, mut request) = fixture();
    request.db_identity = db.retention_identity().unwrap();
    request.seed = seed.into();
    request.input.threads[0].thread_id = seed.into();
    let fence = Fence::default();
    assert_eq!(
        confirm(&db.conn, &request, budget, &fence).unwrap(),
        OnlineOutcome::Hold(reason)
    );
    assert!(db.tombstones().unwrap().is_empty());
    assert_eq!(fence.attempts.load(Ordering::SeqCst), 0);
    assert_eq!(fence.published.load(Ordering::SeqCst), 0);
}

fn sql(db: &Database, text: &str) {
    db.conn.execute_batch(text).unwrap();
}
/// `n` ledger rows for (`run`, `parent`), each with its own request.
fn ledger(db: &Database, run: Option<&str>, parent: Option<&str>, n: u64) {
    db.conn
        .execute(
            "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<?3) \
             INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,parent_run_id,status) \
             SELECT hex(randomblob(16)),0,'p','m',?1,?2,'ok' FROM s",
            params![run, parent, n],
        )
        .unwrap();
}
/// One ledger row with a chosen rowid.
fn ledger_at(db: &Database, run: &str, parent: &str, rowid: i64) {
    db.conn
        .execute(
            "INSERT INTO usage_requests(rowid,request_id,at_ns,provider,model,run_id,parent_run_id,status) \
             VALUES(?1,hex(randomblob(16)),0,'p','m',?2,?3,'ok')",
            params![rowid, run, parent],
        )
        .unwrap();
}
fn saved(db: &Database, run: &str, parent: Option<&str>) {
    db.conn
        .execute(
            "INSERT INTO run_contexts(run_id,role,name,parent_run_id,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns) \
             VALUES(?1,'worker','w',?2,'{}','[]','done',1,0)",
            params![run, parent],
        )
        .unwrap();
}
fn bind(db: &Database, run: &str, thread: &str) {
    db.conn
        .execute(
            "INSERT INTO thread_runs VALUES(?1,?2,?2,0)",
            params![run, thread],
        )
        .unwrap();
}
/// A detached lane with its own thread and root run.
fn lane(db: &Database, thread: &str, root: &str) {
    db.conn
        .execute(
            "INSERT INTO threads(thread_id,root_run_id,archived,created_at_ns,updated_at_ns,source) VALUES(?1,?2,1,0,0,'host')",
            params![thread, root],
        )
        .unwrap();
    db.conn
        .execute(
            "INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,request_hash,scope,policy,management_revision,management_projection_revision,brief_json,brief_revision,start_seed,root_run_id,generation,created_at_ns,updated_at_ns,last_activity_at_ns) \
             VALUES('lane-'||?1,?1,'a','ra','key-'||?1,'hash','lane','detached',1,1,'{}',1,'{}',?2,1,0,0,0)",
            params![thread, root],
        )
        .unwrap();
}
fn tombstone_run(db: &Database, run: &str) {
    sql(
        db,
        &format!("INSERT INTO run_tombstones VALUES('{run}','a','family')"),
    );
}
fn closure_of(threads: &[&str], runs: &[&str]) -> OnlineClosure {
    let mut threads: Vec<String> = threads.iter().map(|s| (*s).to_owned()).collect();
    let mut runs: Vec<String> = runs.iter().map(|s| (*s).to_owned()).collect();
    threads.sort();
    runs.sort();
    OnlineClosure { threads, runs }
}

/// The ten shapes of the equivalence test: (name, seed, build, expected).
type Shape = (
    &'static str,
    &'static str,
    fn(&Database),
    Option<OnlineClosure>,
);
fn shapes() -> Vec<Shape> {
    vec![
        (
            "duplicate rows of an ordinary child",
            "a",
            |db| ledger(db, Some("c1"), Some("ra"), 1_025),
            Some(closure_of(&["a"], &["ra", "c1"])),
        ),
        (
            "an excluded lane root's child",
            "a",
            |db| {
                lane(db, "lt", "lr");
                ledger(db, Some("lr"), Some("ra"), 3);
            },
            Some(closure_of(&["a"], &["ra"])),
        ),
        (
            "a run of a lane thread",
            "a",
            |db| {
                lane(db, "lt", "lr");
                bind(db, "lx", "lt");
                ledger(db, Some("lx"), Some("ra"), 3);
            },
            Some(closure_of(&["a"], &["ra"])),
        ),
        (
            "NULL and a single parent mixed",
            "a",
            |db| {
                ledger(db, Some("c2"), None, 3);
                ledger(db, Some("c2"), Some("ra"), 2);
            },
            Some(closure_of(&["a"], &["ra", "c2"])),
        ),
        (
            "rows without a run",
            "a",
            |db| ledger(db, None, Some("ra"), 2),
            Some(closure_of(&["a"], &["ra"])),
        ),
        (
            "a tombstoned child",
            "a",
            |db| {
                ledger(db, Some("c3"), Some("ra"), 2);
                tombstone_run(db, "c3");
            },
            None,
        ),
        (
            "a run that is its own ledger parent",
            "a",
            |db| ledger(db, Some("ra"), Some("ra"), 2),
            None,
        ),
        (
            "only the ledger parent is tombstoned",
            "a",
            |db| {
                bind(db, "c4", "a");
                ledger(db, Some("c4"), Some("px"), 2);
                tombstone_run(db, "px");
            },
            None,
        ),
        (
            "a saved parent that differs from the ledger parent",
            "a",
            |db| {
                saved(db, "c5", Some("ra"));
                bind(db, "c5", "a");
                ledger(db, Some("c5"), Some("pz"), 2);
            },
            Some(closure_of(&["a"], &["ra", "c5", "pz"])),
        ),
        (
            "ledger rows with a rowid that is not positive",
            "a",
            |db| {
                // The statements this closure replaced paged by `rowid > 0`.
                ledger_at(db, "c7", "ra", 0);
                ledger_at(db, "c8", "ra", -4);
                ledger_at(db, "c9", "ra", -2);
                ledger_at(db, "c9", "ra", 7);
                bind(db, "cm", "a");
                ledger_at(db, "cm", "px", -1);
            },
            Some(closure_of(&["a"], &["ra", "c9", "cm"])),
        ),
        (
            "a chain of ledger ancestors beyond a lane root",
            "lt",
            |db| {
                lane(db, "lt", "lr");
                bind(db, "lr", "lt");
                ledger(db, Some("lr"), Some("lead"), 2);
                saved(db, "lead", Some("lead_root"));
                ledger(db, Some("lead_root"), None, 5);
            },
            Some(closure_of(&["lt"], &["lr"])),
        ),
    ]
}

#[test]
fn closure_matches_the_unbudgeted_relations_for_every_shape() {
    for (name, seed, build, expected) in shapes() {
        let (db, _) = fixture();
        build(&db);
        let want = reference(&db.conn, seed);
        assert_eq!(want, expected, "{name}: the reference itself");
        match got(&db, seed, big()) {
            Got::Ready(closure) => assert_eq!(Some(closure), want, "{name}"),
            other => {
                assert_eq!(other.reason(), Some("FamilyUnresolved"), "{name}");
                assert_eq!(want, None, "{name}");
            }
        }
    }
}

/// A run with two different ledger parents: (a) a lane root without a saved parent,
/// (b) an ancestor beyond the closure, (c) an ordinary member.
fn ambiguous(case: char) -> (Database, &'static str) {
    let (db, _) = fixture();
    let two = |run: &str| {
        ledger(&db, Some(run), Some("p"), 1);
        ledger(&db, Some(run), Some(&"q".repeat(2_048)), 1);
    };
    match case {
        'a' => {
            lane(&db, "lt", "lr");
            two("lr");
            (db, "lt")
        }
        'b' => {
            lane(&db, "lt", "lr");
            ledger(&db, Some("lr"), Some("lead"), 1);
            two("lead");
            (db, "lt")
        }
        'c' => {
            bind(&db, "c6", "a");
            two("c6");
            (db, "a")
        }
        _ => unreachable!(),
    }
}
#[test]
fn two_different_ledger_parents_hold_but_one_parent_resolves() {
    for case in ['a', 'b', 'c'] {
        for analyzed in [false, true] {
            let (db, seed) = ambiguous(case);
            if analyzed {
                sql(&db, "ANALYZE");
            }
            let want = reference(&db.conn, seed).expect("the reference picks one parent");
            let held = got(&db, seed, big());
            assert_eq!(
                held.reason(),
                Some("LedgerParentAmbiguous"),
                "{case} {analyzed}"
            );
            held_without_a_seal(&db, seed, big(), "LedgerParentAmbiguous");
            // The same rows with one parent resolve and match the reference.
            sql(&db, "DELETE FROM usage_requests WHERE parent_run_id = 'p'");
            let one = got(&db, seed, big()).ready();
            assert_eq!(Some(one), reference(&db.conn, seed), "{case} {analyzed}");
            let _ = want;
        }
    }
}
#[test]
fn a_lane_run_with_a_saved_parent_never_reads_its_own_ledger_parents() {
    let (db, _) = fixture();
    lane(&db, "lt", "lr");
    bind(&db, "lr", "lt");
    saved(&db, "lr", Some("lead"));
    ledger(&db, Some("lr"), Some("p"), 1);
    ledger(&db, Some("lr"), Some("q"), 1);
    assert!(got(&db, "lt", big()).reason().is_none());
    assert!(!observed().contains(&Observed::Resolved("lr".into())));
}

fn request_for(db: &Database, threads: &[&str], runs: &[&str]) -> OnlineRequest {
    let (_, mut request) = fixture();
    request.db_identity = db.retention_identity().unwrap();
    request.expected = closure_of(threads, runs);
    request
}
fn usage_rows(db: &Database) -> i64 {
    db.conn
        .query_row("SELECT count(*) FROM usage_requests", [], |r| r.get(0))
        .unwrap()
}

/// ra: 1,500 rows; c1..c8: 600 rows each under ra; l1..l4: excluded lane roots with
/// 1,500 rows each under ra. The old support probe stopped this family at 1,025 rows.
fn representative() -> Database {
    let (db, _) = fixture();
    ledger(&db, Some("ra"), None, 1_500);
    for i in 1..=8 {
        ledger(&db, Some(&format!("c{i}")), Some("ra"), 600);
    }
    for i in 1..=4 {
        lane(&db, &format!("lt{i}"), &format!("l{i}"));
        ledger(&db, Some(&format!("l{i}")), Some("ra"), 1_500);
    }
    db
}
#[test]
fn a_family_with_many_duplicate_ledger_rows_is_confirmed() {
    let db = representative();
    assert_eq!(usage_rows(&db), 12_300);
    let runs: Vec<String> = (1..=8).map(|i| format!("c{i}")).collect();
    let mut runs: Vec<&str> = runs.iter().map(String::as_str).collect();
    runs.push("ra");
    let request = request_for(&db, &["a"], &runs);
    let before = db.tombstones().unwrap();
    // 1,500 rows for ra and 600 for each of c1..c8; the lane roots' rows are never read.
    let exact = OnlineBudget {
        ledger_scan_rows: 6_300,
        ..Default::default()
    };
    let one_less = OnlineBudget {
        ledger_scan_rows: 6_299,
        ..Default::default()
    };
    let over = got(&db, "a", one_less).over();
    assert_eq!(over.reason, "LedgerScanBudget");
    assert_eq!(limit_used(&over), (6_299, 6_300));
    assert_eq!(got(&db, "a", exact).ready(), request.expected);
    let fence = Fence::default();
    let outcome = confirm(&db.conn, &request, exact, &fence).unwrap();
    assert!(
        matches!(outcome, OnlineOutcome::Confirmed(_)),
        "{outcome:?}"
    );
    let after = db.tombstones().unwrap();
    assert!(before.is_empty());
    assert!(after.contains_thread("a"));
    for run in &request.expected.runs {
        assert!(after.contains_run(run), "{run}");
    }
    assert!(!after.contains_run("l1"));
    assert_eq!(usage_rows(&db), 12_300);
    assert_eq!(fence.published.load(Ordering::SeqCst), 1);
}

fn user_question(db: &Database, run: &str) {
    sql(
        db,
        &format!(
            "INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload) VALUES('q','{run}','x','r','{{}}')"
        ),
    );
}
fn eval_sample(db: &Database) {
    sql(
        db,
        "INSERT INTO thread_start_states(thread_id,root_run_id,project_root,repo_prefix,head_commit,diff,captured_at_ns,replayable) VALUES('a','ra','/fixture','','fixture',X'',0,1);
         INSERT INTO eval_samples(thread_id,problem,focus_roles,created_at_ns,updated_at_ns) VALUES('a','p','[]',0,0);",
    );
}
fn recent_activity(db: &Database, request: &OnlineRequest, run: &str) {
    let kind = event_bus::EventKind::from(event_bus::MessageEvent::MessageCompleted {
        run_id: run.into(),
        text: "recent".into(),
    });
    db.conn
        .execute(
            "INSERT INTO events(session_id,schema_version,monotonic_ns,wall_clock_ns,kind,payload,subkind,run_id) VALUES('s',1,0,?1,'Message',?2,'MessageCompleted',?3)",
            params![request.input.now_ns, serde_json::to_string(&kind).unwrap(), run],
        )
        .unwrap();
}

#[test]
fn each_protection_still_holds_the_representative_family_and_no_protection_confirms_it() {
    let runs: Vec<String> = (1..=8).map(|i| format!("c{i}")).collect();
    let mut runs: Vec<&str> = runs.iter().map(String::as_str).collect();
    runs.push("ra");
    for protection in ["question", "pin", "eval", "activity"] {
        let db = representative();
        let mut request = request_for(&db, &["a"], &runs);
        let reason = match protection {
            "question" => {
                user_question(&db, "c3");
                "UnansweredQuestion"
            }
            "pin" => {
                request.input.threads[0].pinned = true;
                "Pinned"
            }
            "eval" => {
                eval_sample(&db);
                "EvaluationSample"
            }
            _ => {
                recent_activity(&db, &request, "c4");
                "RecentActivity"
            }
        };
        assert_hold(&db, &request, OnlineBudget::default(), reason);
    }
    let db = representative();
    let request = request_for(&db, &["a"], &runs);
    let outcome = confirm(
        &db.conn,
        &request,
        OnlineBudget::default(),
        &Fence::default(),
    )
    .unwrap();
    assert!(
        matches!(outcome, OnlineOutcome::Confirmed(_)),
        "{outcome:?}"
    );
}

fn returned_at_least(len: usize) -> bool {
    observed()
        .iter()
        .any(|o| matches!(o, Observed::Returned { len: l, .. } if *l >= len as u64))
}
fn started_with_prefix(prefix: &str) -> bool {
    observed().iter().any(
        |o| matches!(o, Observed::Walk(run) | Observed::Resolved(run) if run.starts_with(prefix)),
    )
}

#[test]
fn an_oversized_identifier_is_refused_per_target_without_being_returned_or_followed() {
    // Larger than the whole default byte budget.
    let huge_len = OnlineBudget::default().side_effect_bytes as usize + 1024 * 1024;
    let huge = "h".repeat(huge_len);
    // (a) a child of ra with an oversized run ID
    let (db, _) = fixture();
    ledger(&db, Some(&huge), Some("ra"), 1);
    let over = got(&db, "a", OnlineBudget::default()).over();
    assert_eq!(over.reason, "SideEffectByteBudget");
    assert_eq!((over.table, over.key), ("usage_requests", "run_id"));
    assert!(limit_used(&over).1 >= huge_len as u64);
    assert!(!returned_at_least(huge_len));
    assert!(!started_with_prefix("hhhh"));
    // The nodes expanded before it were completed.
    assert!(observed().contains(&Observed::Walk("ra".into())));
    held_without_a_seal(&db, "a", OnlineBudget::default(), "SideEffectByteBudget");

    // (b) the ledger parent of a member is oversized
    let (db, _) = fixture();
    saved(&db, "c1", Some("ra"));
    bind(&db, "c1", "a");
    ledger(&db, Some("c1"), Some(&huge), 1);
    let over = got(&db, "a", OnlineBudget::default()).over();
    assert_eq!(over.reason, "SideEffectByteBudget");
    assert_eq!((over.table, over.key), ("usage_requests", "parent_run_id"));
    assert!(limit_used(&over).1 >= huge_len as u64);
    assert!(!returned_at_least(huge_len));
    assert!(!started_with_prefix("hhhh"));
    held_without_a_seal(&db, "a", OnlineBudget::default(), "SideEffectByteBudget");

    // (c) the seed is a lane thread whose root's ledger parent is oversized
    let (db, _) = fixture();
    lane(&db, "lt", "lr");
    ledger(&db, Some("lr"), Some(&huge), 1);
    let over = got(&db, "lt", OnlineBudget::default()).over();
    assert_eq!(over.reason, "SideEffectByteBudget");
    assert_eq!((over.table, over.key), ("usage_requests", "parent_run_id"));
    assert!(!returned_at_least(huge_len));
    assert!(!started_with_prefix("hhhh"));
    held_without_a_seal(&db, "lt", OnlineBudget::default(), "SideEffectByteBudget");
}

#[test]
fn bytes_are_charged_per_row_and_stop_the_statement_that_passes_the_limit() {
    // ra has no saved parent and four rows with the same 1,500-byte parent.
    let (db, _) = fixture();
    let parent = "p".repeat(1_500);
    ledger(&db, Some("ra"), Some(&parent), 4);
    let budget = OnlineBudget {
        side_effect_bytes: 4_096,
        ..Default::default()
    };
    let over = got(&db, "a", budget).over();
    assert_eq!(over.reason, "SideEffectByteBudget");
    assert_eq!((over.table, over.key), ("usage_requests", "parent_run_id"));
    assert_eq!(limit_used(&over), (4_096, 4_500));
    let log = observed();
    // SQLite returned three values (the fourth row is never read), within what it was
    // allowed to return: the 3,000 bytes accepted plus the 4,096 that were left.
    let returned: u64 = log
        .iter()
        .filter_map(|o| match o {
            Observed::Returned { key, len } if key == "ra" => Some(*len),
            _ => None,
        })
        .sum();
    assert_eq!(returned, 4_500);
    assert!(returned <= 3_000 + 4_096);
    // Only the first of them was copied into Rust.
    let copies: Vec<_> = log
        .iter()
        .filter(|o| matches!(o, Observed::Cloned { .. }))
        .collect();
    assert_eq!(
        copies,
        [&Observed::Cloned {
            memo: false,
            len: 1_500
        }]
    );
    held_without_a_seal(&db, "a", budget, "SideEffectByteBudget");
}

#[test]
fn a_memoised_parent_is_charged_again_and_refused_before_it_is_copied() {
    // c1..c3 have the saved parent x; x has no saved parent and one ledger row.
    let (db, _) = fixture();
    for c in ["c1", "c2", "c3"] {
        saved(&db, c, Some("x"));
        bind(&db, c, "a");
    }
    ledger(&db, Some("x"), Some(&"p".repeat(1_500)), 1);
    let budget = OnlineBudget {
        side_effect_bytes: 4_096,
        ..Default::default()
    };
    let over = got(&db, "a", budget).over();
    assert_eq!(over.reason, "SideEffectByteBudget");
    assert_eq!((over.table, over.key), ("usage_requests", "parent_run_id"));
    assert_eq!(limit_used(&over), (4_096, 4_500));
    let log = observed();
    let count = |wanted: &Observed| log.iter().filter(|o| *o == wanted).count();
    assert_eq!(
        log.iter()
            .filter(|o| matches!(o, Observed::Returned { key, .. } if key == "x"))
            .count(),
        1
    );
    assert_eq!(
        count(&Observed::Cloned {
            memo: false,
            len: 1_500
        }),
        1
    );
    assert_eq!(
        count(&Observed::Cloned {
            memo: true,
            len: 1_500
        }),
        1
    );
    assert_eq!(count(&Observed::ReuseRefused { len: 1_500 }), 1);
    held_without_a_seal(&db, "a", budget, "SideEffectByteBudget");
}

pub(super) fn vm_steps(db: &Database, work: impl FnOnce()) -> u64 {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let steps = Arc::new(AtomicU64::new(0));
    let counter = steps.clone();
    db.conn
        .progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    work();
    db.conn.progress_handler(0, None::<fn() -> bool>).unwrap();
    steps.load(Ordering::Relaxed)
}
fn small(rows: u64) -> OnlineBudget {
    OnlineBudget {
        ledger_scan_rows: rows,
        ..big()
    }
}

#[test]
fn the_ledger_row_limit_is_exact_for_the_root_and_for_root_plus_children() {
    let limit = 50;
    // (a) the root alone
    for (rows, over) in [(limit, false), (limit + 1, true)] {
        let (db, _) = fixture();
        ledger(&db, Some("ra"), None, rows);
        let outcome = got(&db, "a", small(limit));
        if over {
            let over = outcome.over();
            assert_eq!(over.reason, "LedgerScanBudget");
            assert_eq!(limit_used(&over), (limit, limit + 1));
            assert_eq!(count(&over, "usage_requests", "run_id"), limit + 1);
            held_without_a_seal(&db, "a", small(limit), "LedgerScanBudget");
        } else {
            outcome.ready();
        }
    }
    // (b) the root and a child that has the root as its ledger parent
    for (extra, over) in [(0, false), (1, true)] {
        let (db, _) = fixture();
        ledger(&db, Some("ra"), None, 20);
        bind(&db, "c1", "a");
        ledger(&db, Some("c1"), Some("ra"), 30 + extra);
        let outcome = got(&db, "a", small(limit));
        if over {
            assert_eq!(limit_used(&outcome.over()), (limit, limit + 1));
        } else {
            outcome.ready();
        }
    }
    // (c) stopping at the limit does not follow the number of rows
    let cost = |rows: u64| {
        let (db, _) = fixture();
        ledger(&db, Some("ra"), None, rows);
        vm_steps(&db, || {
            got(&db, "a", small(limit)).over();
        })
    };
    let (just_over, far_over) = (cost(limit + 1), cost(20 * limit));
    assert!(
        just_over.abs_diff(far_over) <= 64,
        "{just_over} against {far_over}"
    );
}

#[test]
fn many_walks_to_the_same_root_read_its_rows_once() {
    let rows = 200;
    let (db, _) = fixture();
    // 63 runs whose saved parent is `rr`, whose ledger rows all name `top`.
    for i in 0..63 {
        let run = format!("m{i:02}");
        saved(&db, &run, Some("rr"));
        bind(&db, &run, "a");
    }
    ledger(&db, Some("rr"), Some("top"), rows);
    let budget = small(rows);
    assert_eq!(got(&db, "a", budget).ready().runs.len(), 63 + 3);
    let log = observed();
    let resolved = |run: &str| {
        log.iter()
            .filter(|o| **o == Observed::Resolved(run.into()))
            .count()
    };
    assert_eq!(resolved("rr"), 1);
    // The root's one row was read from SQLite; every other Walk (and the root's own
    // parent edge) reached it through the memo.
    let from_memo = log
        .iter()
        .filter(|o| matches!(o, Observed::Cloned { memo: true, .. }))
        .count();
    assert!(from_memo >= 63, "{from_memo}");
    let walks = log
        .iter()
        .filter(|o| matches!(o, Observed::Walk(run) if run.starts_with('m')))
        .count();
    assert_eq!(walks, 63);
    // One row short of what a single scan needs holds, so the scans were not repeated.
    let over = got(&db, "a", small(rows - 1)).over();
    assert_eq!(limit_used(&over), (rows - 1, rows));
    assert_eq!(count(&over, "usage_requests", "run_id"), rows);
}

#[test]
fn duplicate_children_cost_one_seek_each_whatever_their_number() {
    let cost = |duplicates: u64| {
        let (db, _) = fixture();
        lane(&db, "lt", "lr");
        ledger(&db, Some("lr"), Some("ra"), duplicates);
        ledger(&db, Some("c1"), Some("ra"), 1);
        vm_steps(&db, || {
            assert_eq!(got(&db, "a", big()).ready().runs, ["c1", "ra"]);
        })
    };
    let (few, many) = (cost(2_000), cost(20_000));
    assert!(few.abs_diff(many) <= 64, "{few} against {many}");
    let (db, _) = fixture();
    for sql in [
        super::super::online_ledger::FIRST_CHILD_SQL,
        super::super::online_ledger::NEXT_CHILD_SQL,
    ] {
        let plan = db
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params!["p", "r", 1], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("; ");
        assert!(
            plan.contains("COVERING INDEX idx_usage_requests_parent_run"),
            "{plan}"
        );
        assert!(!plan.contains("TEMP B-TREE"), "{plan}");
    }
}

#[test]
fn an_identifier_is_measured_before_it_is_read() {
    let (db, _) = fixture();
    for sql in [
        super::super::online_ledger::PARENT_SQL,
        super::super::online_ledger::FIRST_CHILD_SQL,
        super::super::online_ledger::NEXT_CHILD_SQL,
    ] {
        let ops = db
            .conn
            .prepare(&format!("EXPLAIN {sql}"))
            .unwrap()
            .query_map(params!["p", 5, 100], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let compare = ops
            .iter()
            .find(|(_, op, _)| matches!(op.as_str(), "Gt" | "Ge" | "Lt" | "Le"))
            .map(|(addr, ..)| *addr)
            .expect("the length is compared");
        let columns: Vec<_> = ops.iter().filter(|(_, op, _)| op == "Column").collect();
        // Every read before the comparison is a length read (OPFLAG_LENGTHARG or
        // OPFLAG_TYPEOFARG); a read of the value comes only after it.
        assert!(
            columns
                .iter()
                .filter(|(addr, ..)| *addr < compare)
                .all(|(.., p5)| p5 & 0xc0 != 0)
                && columns.iter().any(|(addr, ..)| *addr < compare),
            "{sql}: {ops:?}"
        );
        assert!(
            columns
                .iter()
                .filter(|(.., p5)| p5 & 0xc0 == 0)
                .all(|(addr, ..)| *addr > compare),
            "{sql}: {ops:?}"
        );
    }
}

#[test]
fn a_lane_ancestor_beyond_the_closure_is_read_up_to_the_limit_and_no_further() {
    let limit = 50;
    // lt's root lr has one ledger row (parent `lead`); `lead` has a saved parent
    // `lead_root`, which is outside the closure and has `rows` rows without a parent.
    let build = |rows: u64| {
        let (db, _) = fixture();
        lane(&db, "lt", "lr");
        bind(&db, "lr", "lt");
        ledger(&db, Some("lr"), Some("lead"), 1);
        saved(&db, "lead", Some("lead_root"));
        ledger(&db, Some("lead_root"), None, rows);
        db
    };
    let db = build(limit - 1);
    let mut request = request_for(&db, &["lt"], &["lr"]);
    request.seed = "lt".into();
    request.input.threads[0].thread_id = "lt".into();
    let outcome = confirm(&db.conn, &request, small(limit), &Fence::default()).unwrap();
    assert!(
        matches!(outcome, OnlineOutcome::Confirmed(_)),
        "{outcome:?}"
    );
    let tombstones = db.tombstones().unwrap();
    assert!(tombstones.contains_thread("lt") && tombstones.contains_run("lr"));
    for kept in ["lead", "lead_root", "ra"] {
        assert!(!tombstones.contains_run(kept), "{kept}");
    }
    let over = got(&build(limit), "lt", small(limit)).over();
    assert_eq!(over.reason, "LedgerScanBudget");
    assert_eq!(limit_used(&over), (limit, limit + 1));
    let cost = |rows: u64| {
        let db = build(rows);
        vm_steps(&db, || {
            got(&db, "lt", small(limit)).over();
        })
    };
    let (at, far) = (cost(limit), cost(20 * limit));
    assert!(at.abs_diff(far) <= 64, "{at} against {far}");
}

#[test]
fn the_member_limit_counts_children_known_only_to_the_ledger() {
    let budget = OnlineBudget {
        members: 64,
        ..Default::default()
    };
    let members = budget.members;
    let (db, _) = fixture();
    // `a` and `ra` and the rest known only to the ledger.
    for i in 0..members - 2 {
        ledger(&db, Some(&format!("c{i:02}")), Some("ra"), 1);
    }
    assert_eq!(got(&db, "a", budget).ready().runs.len(), members - 1);
    ledger(&db, Some("overflow"), Some("ra"), 1);
    let over = got(&db, "a", budget).over();
    assert_eq!(over.reason, "ClosureMemberBudget");
}

#[test]
fn a_ledger_hold_writes_one_line_at_every_entry_with_its_limit_and_use() {
    let (db, req) = fixture();
    ledger(&db, Some("ra"), None, 11);
    let budget = OnlineBudget {
        ledger_scan_rows: 10,
        ..Default::default()
    };
    for entry in [Entry::Closure, Entry::Prepare, Entry::Confirm] {
        let line = over_at(&db, &req, budget, "LedgerScanBudget", entry);
        assert_fields(
            &line,
            &[
                ("table", "\"usage_requests\""),
                ("key", "\"run_id\""),
                ("limit", "10"),
                ("used", "11"),
            ],
        );
        assert!(
            field(&line, "tally")
                .unwrap()
                .contains("(\"usage_requests\", \"run_id\", 11)"),
            "{line}"
        );
    }
    let (db, req) = fixture();
    ledger(&db, Some("ra"), Some(&"p".repeat(1_500)), 4);
    let budget = OnlineBudget {
        side_effect_bytes: 4_096,
        ..Default::default()
    };
    for entry in [Entry::Closure, Entry::Prepare, Entry::Confirm] {
        let line = over_at(&db, &req, budget, "SideEffectByteBudget", entry);
        assert_fields(
            &line,
            &[
                ("table", "\"usage_requests\""),
                ("key", "\"parent_run_id\""),
                ("limit", "4096"),
                ("used", "4500"),
            ],
        );
        assert!(
            field(&line, "tally")
                .unwrap()
                .contains("(\"usage_requests\", \"run_id\", 3)"),
            "{line}"
        );
    }
    // An ambiguous parent is a plain hold, not a budget, and writes no budget line.
    let (db, req) = fixture();
    ledger(&db, Some("ra"), Some("p"), 1);
    ledger(&db, Some("ra"), Some("q"), 1);
    let (outcome, lines) = over_lines(|| {
        db.retention_online_closure(&req.seed, OnlineBudget::default())
            .unwrap()
    });
    assert_eq!(outcome, OnlineOutcome::Hold("LedgerParentAmbiguous"));
    assert!(lines.is_empty(), "{lines:?}");
}
