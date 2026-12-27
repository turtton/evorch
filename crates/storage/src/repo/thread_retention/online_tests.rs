use super::*;
#[path = "online_ledger_tests.rs"]
mod ledger_tests;
#[path = "online_screen_tests.rs"]
mod screen_tests;
use crate::thread_retention::{BindingInput, RetentionInput, SidebarThread, ThreadRetentionPolicy};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Default)]
struct Fence {
    seals: Arc<AtomicUsize>,
    published: Arc<AtomicUsize>,
    /// Every `try_seal`, whether or not its seal is still held: a hold decided before the
    /// seal must never have asked for one.
    attempts: Arc<AtomicUsize>,
}
struct Token {
    seals: Arc<AtomicUsize>,
    published: Arc<AtomicUsize>,
}
impl CommitFence for Fence {
    fn try_seal(&self) -> Option<Box<dyn crate::thread_retention::online::SealedCommit>> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        self.seals.fetch_add(1, Ordering::SeqCst);
        Some(Box::new(Token {
            seals: self.seals.clone(),
            published: self.published.clone(),
        }))
    }
}
impl crate::thread_retention::online::SealedCommit for Token {
    fn publish(&mut self, _: &ConfirmedFamily) {
        self.published.fetch_add(1, Ordering::SeqCst);
    }
}
impl Drop for Token {
    fn drop(&mut self) {
        self.seals.fetch_sub(1, Ordering::SeqCst);
    }
}
fn fixture() -> (Database, OnlineRequest) {
    let db = Database::open_in_memory().unwrap();
    db.conn.execute_batch("INSERT INTO retention_binding VALUES(1,'/synthetic/root','/synthetic/sidebar',0);
      INSERT INTO threads(thread_id,root_run_id,archived,created_at_ns,updated_at_ns,source) VALUES('a','ra',1,0,0,'host');
      INSERT INTO thread_runs VALUES('ra','a','ra',0);
      INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns) VALUES('ra','worker','w','{}','[]','done',1,0);").unwrap();
    let request = OnlineRequest {
        db_identity: db.retention_identity().unwrap(),
        seed: "a".into(),
        expected: OnlineClosure {
            threads: vec!["a".into()],
            runs: vec!["ra".into()],
        },
        binding: BindingInput {
            ownership_root: "/synthetic/root".into(),
            sidebar_path: "/synthetic/sidebar".into(),
        },
        policy: ThreadRetentionPolicy::default(),
        input: RetentionInput {
            threads: vec![SidebarThread {
                thread_id: "a".into(),
                archived: true,
                archived_at_s: Some(0),
                pinned: false,
                updated_at_s: 0,
                created_at_s: 0,
                archive_revision: Some(1),
                pin_revision: Some(0),
            }],
            ownership_root: "/synthetic/root".into(),
            sidebar_path: "/synthetic/sidebar".into(),
            now_ns: 7 * NANOS_PER_DAY,
        },
    };
    (db, request)
}
fn assert_hold(db: &Database, req: &OnlineRequest, budget: OnlineBudget, reason: &'static str) {
    let fence = Fence::default();
    assert_eq!(
        confirm(&db.conn, req, budget, &fence).unwrap(),
        OnlineOutcome::Hold(reason)
    );
    assert!(db.tombstones().unwrap().is_empty());
    assert_eq!(fence.published.load(Ordering::SeqCst), 0);
    assert_eq!(fence.seals.load(Ordering::SeqCst), 0);
    assert_eq!(fence.attempts.load(Ordering::SeqCst), 0);
}
#[test]
fn deadline_boundaries_zero_legacy_and_overflow_are_safe() {
    let (db, mut req) = fixture();
    req.input.now_ns -= 1;
    assert_hold(&db, &req, OnlineBudget::default(), "MemberNotDue");
    req.input.now_ns += 1;
    assert!(matches!(
        db.retention_online_prepare(&req, OnlineBudget::default())
            .unwrap(),
        OnlineOutcome::Ready(_)
    ));
    req.input.now_ns += 1;
    assert!(matches!(
        db.retention_online_prepare(&req, OnlineBudget::default())
            .unwrap(),
        OnlineOutcome::Ready(_)
    ));
    req.policy.archived_delete_after_days = 0;
    assert_hold(&db, &req, OnlineBudget::default(), "DeletionDisabled");
    req.policy.archived_delete_after_days = u32::MAX;
    assert_hold(&db, &req, OnlineBudget::default(), "InvalidDeadline");
    req.policy = ThreadRetentionPolicy::default();
    req.input.threads[0].archived_at_s = Some(i64::MAX);
    assert_hold(&db, &req, OnlineBudget::default(), "MemberNotDue");
    req.input.threads[0].archived_at_s = None;
    // Legacy archives still go through plan C, not an immediate-delete shortcut.
    db.conn.execute("INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload) VALUES('q','ra','ra','r','{}')",[]).unwrap();
    assert_hold(&db, &req, OnlineBudget::default(), "UnansweredQuestion");
}
#[test]
fn activity_and_changed_closure_are_rechecked_after_preflight() {
    let (db, req) = fixture();
    assert!(matches!(
        db.retention_online_prepare(&req, OnlineBudget::default())
            .unwrap(),
        OnlineOutcome::Ready(_)
    ));
    let kind = event_bus::EventKind::from(event_bus::MessageEvent::MessageCompleted {
        run_id: "ra".into(),
        text: "recent".into(),
    });
    db.conn.execute("INSERT INTO events(session_id,schema_version,monotonic_ns,wall_clock_ns,kind,payload,subkind,run_id) VALUES('s',1,0,?1,'Message',?2,'MessageCompleted','ra')",params![req.input.now_ns,serde_json::to_string(&kind).unwrap()]).unwrap();
    assert_hold(&db, &req, OnlineBudget::default(), "RecentActivity");
    db.conn.execute("DELETE FROM events", []).unwrap();
    db.conn.execute("INSERT INTO threads(thread_id,parent_thread_id,archived,created_at_ns,updated_at_ns,source) VALUES('b','a',1,0,0,'host')",[]).unwrap();
    assert_hold(&db, &req, OnlineBudget::default(), "ClosureChanged");
}
/// The shape of #2156: `thread-120` is its own parent and names the escalation's root
/// run, and the escalation from its earlier run is its child. Both are due.
fn self_parent_family(seed: &str) -> (Database, OnlineRequest) {
    let (db, mut req) = fixture();
    db.conn.execute_batch("INSERT INTO threads(thread_id,parent_thread_id,root_run_id,escalation_source_run_id,archived,created_at_ns,updated_at_ns,source)
        VALUES('thread-120','thread-120','run-692',NULL,1,0,0,'host'),('escalation-run-692','thread-120','run-692','run-691',1,0,0,'host');
      INSERT INTO thread_runs VALUES('run-691','thread-120','run-691',0),('run-692','escalation-run-692','run-692',0);
      INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns) VALUES('run-691','worker','w','{}','[]','done',1,0),('run-692','worker','w','{}','[]','done',1,0);").unwrap();
    req.seed = seed.into();
    req.expected = OnlineClosure {
        threads: vec!["escalation-run-692".into(), "thread-120".into()],
        runs: vec!["run-691".into(), "run-692".into()],
    };
    let template = req.input.threads.remove(0);
    req.input.threads = req
        .expected
        .threads
        .iter()
        .map(|id| SidebarThread {
            thread_id: id.clone(),
            ..template.clone()
        })
        .collect();
    (db, req)
}
#[test]
fn a_thread_that_is_its_own_parent_is_screened_prepared_and_confirmed() {
    for seed in ["thread-120", "escalation-run-692"] {
        let budget = OnlineBudget::default();
        let (db, req) = self_parent_family(seed);
        let ready = OnlineOutcome::Ready(req.expected.clone());
        assert_eq!(
            db.retention_online_screened_closure(seed, budget, &req.input, req.policy)
                .unwrap(),
            ready,
            "{seed}"
        );
        assert_eq!(
            db.retention_online_prepare(&req, budget).unwrap(),
            ready,
            "{seed}"
        );
        let outcome = confirm(&db.conn, &req, budget, &Fence::default()).unwrap();
        assert!(
            matches!(outcome, OnlineOutcome::Confirmed(_)),
            "{seed}: {outcome:?}"
        );
    }
    // The screen climbs from the child through the self-parent row to its protection.
    let (db, mut req) = self_parent_family("escalation-run-692");
    req.input
        .threads
        .iter_mut()
        .find(|t| t.thread_id == "thread-120")
        .unwrap()
        .pinned = true;
    assert_eq!(
        db.retention_online_screened_closure(
            &req.seed,
            OnlineBudget::default(),
            &req.input,
            req.policy
        )
        .unwrap(),
        OnlineOutcome::Hold("Pinned")
    );
    assert_hold(&db, &req, OnlineBudget::default(), "Pinned");
}
#[test]
fn multi_family_closure_is_all_or_nothing() {
    for protection in ["pin", "archive", "deadline"] {
        let (db, mut req) = fixture();
        db.conn.execute("INSERT INTO threads(thread_id,parent_thread_id,archived,created_at_ns,updated_at_ns,source) VALUES('b','a',1,0,0,'host')",[]).unwrap();
        req.expected.threads.push("b".into());
        let mut b = req.input.threads[0].clone();
        b.thread_id = "b".into();
        let reason = match protection {
            "pin" => {
                b.pinned = true;
                "Pinned"
            }
            "archive" => {
                b.archived = false;
                "MemberNotArchived"
            }
            _ => {
                b.archived_at_s = Some(1);
                "MemberNotDue"
            }
        };
        req.input.threads.push(b);
        assert_hold(&db, &req, OnlineBudget::default(), reason);
    }
}
#[test]
fn bounded_confirmation_publishes_only_after_commit_and_never_reads_owners() {
    let (db, req) = fixture();
    let fence = Fence::default();
    let result = confirm(&db.conn, &req, OnlineBudget::default(), &fence).unwrap();
    assert!(matches!(result, OnlineOutcome::Confirmed(_)));
    assert!(db.tombstones().unwrap().contains_run("ra"));
    assert_eq!(fence.published.load(Ordering::SeqCst), 1);
    assert_eq!(fence.seals.load(Ordering::SeqCst), 0);
    assert_eq!(
        db.conn
            .query_row("SELECT count(*) FROM reclaim_jobs", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
}
#[test]
fn commit_failure_rolls_back_all_tombstones_and_does_not_publish() {
    let (db, req) = fixture();
    db.conn.execute_batch("CREATE TEMP TRIGGER fail_confirm BEFORE INSERT ON reclaim_jobs BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    let fence = Fence::default();
    assert!(confirm(&db.conn, &req, OnlineBudget::default(), &fence).is_err());
    assert!(db.tombstones().unwrap().is_empty());
    assert_eq!(fence.published.load(Ordering::SeqCst), 0);
    assert_eq!(fence.seals.load(Ordering::SeqCst), 0);
}
#[test]
fn budgets_and_binding_refuse_before_any_partial_tombstone() {
    let (db, mut req) = fixture();
    assert_hold(
        &db,
        &req,
        OnlineBudget {
            members: 1,
            ..Default::default()
        },
        "ClosureMemberBudget",
    );
    assert_hold(
        &db,
        &req,
        OnlineBudget {
            edges: 1,
            ..Default::default()
        },
        "ClosureEdgeBudget",
    );
    assert_hold(
        &db,
        &req,
        OnlineBudget {
            side_effect_rows: 0,
            ..Default::default()
        },
        "SideEffectRowBudget",
    );
    assert_hold(
        &db,
        &req,
        OnlineBudget {
            side_effect_bytes: 1,
            ..Default::default()
        },
        "SideEffectByteBudget",
    );
    db.conn.execute("INSERT INTO tasks(id,status,created_at_ns,updated_at_ns,parent_run_id) VALUES('t','completed',0,0,'ra')",[]).unwrap();
    assert_hold(
        &db,
        &req,
        OnlineBudget {
            tasks: 0,
            ..Default::default()
        },
        "TaskBudget",
    );
    req.binding.sidebar_path = "/different".into();
    assert_hold(&db, &req, OnlineBudget::default(), "BindingMismatch");
}
#[test]
fn trigger_targets_and_protection_sources_have_keyed_query_plans() {
    let (db, _) = fixture();
    for (table, key) in [
        ("pr_auto_fix_state", "destination_thread_id"),
        ("pr_notices", "destination_thread_id"),
        ("lane_recovery_episodes", "destination_thread_id"),
        ("lane_recovery_episodes", "saved_root_run_id"),
        ("lane_handoffs", "source_run_id"),
        ("recovery_claim_members", "run_id"),
        ("restart_expected_members", "run_id"),
        ("recovery_members", "run_id"),
        ("threads", "escalation_source_run_id"),
    ] {
        let sql = format!("EXPLAIN QUERY PLAN SELECT * FROM {table} WHERE {key}=?1 LIMIT 4097");
        let plan = db
            .conn
            .prepare(&sql)
            .unwrap()
            .query_map(["a"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("; ");
        assert!(
            plan.contains(&format!("SEARCH {table} USING")),
            "{table}: {plan}"
        );
        assert!(!plan.contains(&format!("SCAN {table}")), "{table}: {plan}");
    }
}

/// Grows the fixture family `a` to `members` members (thread `a` plus runs).
fn grow_to(db: &Database, req: &mut OnlineRequest, members: usize) {
    let extra = members - 2;
    db.conn
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 WHERE ?1>=1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO thread_runs SELECT printf('extra-%05d',i),'a','ra',0 FROM n",
            [extra as i64],
        )
        .unwrap();
    req.expected
        .runs
        .extend((1..=extra).map(|i| format!("extra-{i:05}")));
    req.expected.runs.sort();
}

#[test]
fn adopted_member_limit_and_one_above_are_atomic() {
    let (db, mut req) = fixture();
    let budget = OnlineBudget {
        members: 64,
        ..Default::default()
    };
    grow_to(&db, &mut req, budget.members);
    assert!(matches!(
        db.retention_online_prepare(&req, budget).unwrap(),
        OnlineOutcome::Ready(_)
    ));
    db.conn
        .execute("INSERT INTO thread_runs VALUES('overflow','a','ra',0)", [])
        .unwrap();
    assert_hold(&db, &req, budget, "ClosureMemberBudget");
}

#[test]
fn a_fully_archived_expired_family_of_65_members_is_deleted_under_the_default_budget() {
    let (db, mut req) = fixture();
    grow_to(&db, &mut req, 65);
    assert_eq!(req.expected.threads.len() + req.expected.runs.len(), 65);
    let fence = Fence::default();
    let OnlineOutcome::Confirmed(confirmed) =
        confirm(&db.conn, &req, OnlineBudget::default(), &fence).unwrap()
    else {
        panic!("a 65-member family must not be held under the default budget");
    };
    assert_eq!(confirmed.runs, req.expected.runs);
    let tombstones = db.tombstones().unwrap();
    assert!(tombstones.contains_thread("a"));
    assert!(req.expected.runs.iter().all(|r| tombstones.contains_run(r)));
    assert_eq!(fence.published.load(Ordering::SeqCst), 1);
}

#[test]
fn a_family_above_1024_members_is_still_held_by_the_member_budget() {
    let (db, mut req) = fixture();
    grow_to(&db, &mut req, 1_025);
    assert_hold(&db, &req, OnlineBudget::default(), "ClosureMemberBudget");
    // The other limits widened, the member limit alone decides: 1,024 is the last family that
    // is accepted and one member more is held before anything is deleted.
    let wide = OnlineBudget {
        edges: u64::MAX / 4,
        side_effect_rows: usize::MAX / 4,
        ..Default::default()
    };
    assert!(matches!(
        db.retention_online_closure("a", wide).unwrap(),
        OnlineOutcome::Hold("ClosureMemberBudget")
    ));
    let (db, mut req) = fixture();
    grow_to(&db, &mut req, 1_024);
    assert!(matches!(
        db.retention_online_prepare(&req, wide).unwrap(),
        OnlineOutcome::Ready(_)
    ));
}

#[test]
fn the_default_budget_keeps_the_measured_limits() {
    let budget = OnlineBudget::default();
    assert_eq!(
        (budget.members, budget.tasks, budget.edges),
        (1_024, 256, 16_384)
    );
    assert_eq!(
        (
            budget.ledger_scan_rows,
            budget.side_effect_rows,
            budget.side_effect_bytes,
        ),
        (131_072, 4_096, 4 * 1024 * 1024)
    );
}

#[test]
fn a_1024_member_family_is_confirmed_by_default_and_held_by_the_previous_edge_or_row_limit() {
    // One thread with 1,023 runs costs about 12 closure edges and 3 side-effect rows per run.
    let (db, mut req) = fixture();
    grow_to(&db, &mut req, 1_024);
    let previous_edges = OnlineBudget {
        edges: 2_048,
        ..Default::default()
    };
    assert_hold(&db, &req, previous_edges, "ClosureEdgeBudget");
    let previous_rows = OnlineBudget {
        side_effect_rows: 1_024,
        ..Default::default()
    };
    assert_hold(&db, &req, previous_rows, "SideEffectRowBudget");
    assert!(matches!(
        confirm(&db.conn, &req, OnlineBudget::default(), &Fence::default()).unwrap(),
        OnlineOutcome::Confirmed(_)
    ));
}

/// The shape of the largest family measured for #1517: one thread with 624 runs, 30-byte run
/// IDs and 117 usage-ledger rows per run.
#[test]
fn the_largest_measured_family_shape_is_confirmed_only_with_all_four_raised_limits() {
    const RUNS: usize = 624;
    const ROWS_PER_RUN: usize = 117;
    let (db, mut req) = fixture();
    let runs: Vec<String> = (0..RUNS).map(|i| format!("run-{i:026}")).collect();
    let root = &runs[0];
    let last = RUNS - 1;
    db.conn
        .execute_batch(&format!(
            "BEGIN;
             DELETE FROM thread_runs;
             DELETE FROM run_contexts;
             UPDATE threads SET root_run_id='{root}' WHERE thread_id='a';
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<{last})
             INSERT INTO thread_runs SELECT printf('run-%026d',i),'a','{root}',0 FROM n;
             INSERT INTO run_contexts(run_id,role,name,parent_run_id,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns)
             SELECT run_id,'worker','w',nullif('{root}',run_id),'{{}}','[]','done',1,0 FROM thread_runs;
             WITH RECURSIVE s(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM s WHERE i<{ROWS_PER_RUN})
             INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,parent_run_id,status)
             SELECT run_id||'-'||i,0,'p','m',run_id,nullif('{root}',run_id),'ok' FROM thread_runs,s;
             COMMIT;"
        ))
        .unwrap();
    req.expected.runs = runs;
    let default = OnlineBudget::default();
    for (previous, reason) in [
        (
            OnlineBudget {
                edges: 2_048,
                ..default
            },
            "ClosureEdgeBudget",
        ),
        (
            OnlineBudget {
                ledger_scan_rows: 16_384,
                ..default
            },
            "LedgerScanBudget",
        ),
        (
            OnlineBudget {
                side_effect_bytes: 1024 * 1024,
                ..default
            },
            "SideEffectByteBudget",
        ),
        (
            OnlineBudget {
                side_effect_rows: 1_024,
                ..default
            },
            "SideEffectRowBudget",
        ),
    ] {
        assert_hold(&db, &req, previous, reason);
    }
    let outcome = confirm(&db.conn, &req, default, &Fence::default()).unwrap();
    assert!(
        matches!(outcome, OnlineOutcome::Confirmed(_)),
        "{outcome:?}"
    );
}

#[test]
fn failed_reclaim_family_does_not_starve_the_next_live_writer_page() {
    let (db, req) = fixture();
    confirm(&db.conn, &req, OnlineBudget::default(), &Fence::default()).unwrap();
    db.conn.execute_batch("CREATE TEMP TRIGGER fail_reclaim_a BEFORE UPDATE ON reclaim_jobs WHEN OLD.family_key='a' BEGIN SELECT RAISE(ABORT,'injected reclaim failure'); END;
        INSERT INTO thread_tombstones VALUES('b','b',0);
        INSERT INTO reclaim_jobs(family_key,state,cursor_json,created_at_ns,updated_at_ns) VALUES('b','db_pending','{}',0,0);").unwrap();
    let budget = crate::thread_retention::ReclaimBudget {
        max_transactions: 1,
    };
    let (failed, cursor) =
        super::super::reclaim::reclaim_step_rotating(&db.conn, budget, None).unwrap();
    assert!(failed.last_error.is_some());
    assert_eq!(cursor.as_deref(), Some("a"));
    let (advanced, next) =
        super::super::reclaim::reclaim_step_rotating(&db.conn, budget, cursor.as_deref()).unwrap();
    assert!(advanced.last_error.is_none());
    assert_eq!(advanced.transactions, 1);
    assert_eq!(next.as_deref(), Some("b"));
}

#[test]
fn changed_database_identity_is_rejected_inside_confirmation() {
    let (db, req) = fixture();
    db.conn
        .execute("UPDATE retention_identity SET db_id='other' WHERE id=1", [])
        .unwrap();
    assert_hold(
        &db,
        &req,
        OnlineBudget::default(),
        "DatabaseIdentityMismatch",
    );
}

#[test]
fn initial_reclaim_page_includes_an_empty_sql_family_key() {
    let db = Database::open_in_memory().unwrap();
    db.conn.execute("INSERT INTO reclaim_jobs(family_key,state,cursor_json,created_at_ns,updated_at_ns) VALUES('','db_pending','{}',0,0)", []).unwrap();
    let (_, cursor) = crate::repo::thread_retention::reclaim::reclaim_step_rotating(
        &db.conn,
        crate::thread_retention::ReclaimBudget::default(),
        None,
    )
    .unwrap();
    assert_eq!(cursor.as_deref(), Some(""));
}

#[test]
fn supplemental_protection_must_clear_before_confirmation() {
    let (db, req) = fixture();
    db.conn.execute_batch("INSERT INTO restart_transactions(restart_id,capture_id,revision,phase,metadata_json,old_builtin_tool_names_json,purpose) VALUES('restart','capture',0,'adopted','{}','[]','clean_stop');
        INSERT INTO restart_expected_members(restart_id,run_id,root_run_id,member_json) VALUES('restart','ra','ra','{}');").unwrap();
    assert_hold(&db, &req, OnlineBudget::default(), "RestartEvidence");
    db.conn
        .execute("UPDATE restart_transactions SET phase='completed'", [])
        .unwrap();
    assert!(matches!(
        db.retention_online_prepare(&req, OnlineBudget::default())
            .unwrap(),
        OnlineOutcome::Ready(_)
    ));

    db.conn.execute_batch("INSERT INTO recovery_manifests(manifest_id,schema_version,committed,member_count,edge_count,edges_json) VALUES('manifest',1,1,1,0,'[]');
        INSERT INTO recovery_members(manifest_id,run_id,incarnation,intent_revision,resume,record_json) VALUES('manifest','ra','old',0,1,'{}');
        INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('claim','manifest','prepared');
        INSERT INTO recovery_claim_members(claim_id,run_id,old_incarnation,reserved_revision,new_incarnation) VALUES('claim','ra','old',0,'new');").unwrap();
    assert_hold(&db, &req, OnlineBudget::default(), "PreparedRecoveryClaim");
    db.conn
        .execute("UPDATE recovery_claims SET state='released'", [])
        .unwrap();
    assert!(matches!(
        db.retention_online_prepare(&req, OnlineBudget::default())
            .unwrap(),
        OnlineOutcome::Ready(_)
    ));

    db.conn.execute_batch("INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,request_hash,scope,policy,management_revision,management_projection_revision,brief_json,brief_revision,start_seed,root_run_id,generation,created_at_ns,updated_at_ns,last_activity_at_ns) VALUES('lane','a','a','ra','creation','hash','lane','detached',3,1,'{}',1,'{}','ra',1,0,0,0);").unwrap();
    assert_hold(
        &db,
        &req,
        OnlineBudget::default(),
        "MembershipProjectionPending",
    );
    db.conn
        .execute("UPDATE lanes SET management_projection_revision=3", [])
        .unwrap();
    assert!(matches!(
        confirm(&db.conn, &req, OnlineBudget::default(), &Fence::default()).unwrap(),
        OnlineOutcome::Confirmed(_)
    ));
}

#[test]
fn committed_manifest_links_sidebar_families_but_superseded_manifest_does_not() {
    for superseded in [false, true] {
        let (db, mut req) = fixture();
        db.conn.execute_batch("INSERT INTO threads(thread_id,root_run_id,archived,created_at_ns,updated_at_ns,source) VALUES('b','rb',1,0,0,'host');
            INSERT INTO thread_runs VALUES('rb','b','rb',0);
            INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns) VALUES('rb','worker','w','{}','[]','done',1,0);
            INSERT INTO recovery_manifests(manifest_id,schema_version,committed,member_count,edge_count,edges_json) VALUES('manifest',1,1,2,0,'[]');
            INSERT INTO recovery_members(manifest_id,run_id,incarnation,intent_revision,resume,record_json) VALUES('manifest','ra','old',0,1,'{}'),('manifest','rb','old',0,1,'{}');").unwrap();
        db.conn
            .execute("UPDATE recovery_manifests SET superseded=?1", [superseded])
            .unwrap();
        req.expected = match db
            .retention_online_closure("a", OnlineBudget::default())
            .unwrap()
        {
            OnlineOutcome::Ready(closure) => closure,
            other => panic!("{other:?}"),
        };
        let mut b = req.input.threads[0].clone();
        b.thread_id = "b".into();
        b.pinned = true;
        req.input.threads.push(b);
        if !superseded {
            assert_eq!(req.expected.threads, ["a", "b"]);
            assert_hold(&db, &req, OnlineBudget::default(), "Pinned");
            req.input.threads[1].pinned = false;
        } else {
            assert_eq!(req.expected.threads, ["a"]);
        }
        assert!(matches!(
            confirm(&db.conn, &req, OnlineBudget::default(), &Fence::default()).unwrap(),
            OnlineOutcome::Confirmed(_)
        ));
        let tombstones = db.tombstones().unwrap();
        assert!(tombstones.contains_run("ra"));
        assert_eq!(tombstones.contains_run("rb"), !superseded);
    }
}

#[test]
fn excluded_escalation_lane_rows_are_metered_before_closure_filters() {
    fn populated(count: usize) -> (Database, OnlineRequest) {
        let (db, request) = fixture();
        db.conn.execute_batch(&format!("
            BEGIN;
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{count})
            INSERT INTO threads(thread_id,escalation_source_run_id,created_at_ns,updated_at_ns,source)
            SELECT printf('excluded-%05d',i),'ra',0,0,'host' FROM n;
            INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,
                request_hash,scope,policy,management_revision,management_projection_revision,
                brief_json,brief_revision,start_seed,root_run_id,generation,created_at_ns,
                updated_at_ns,last_activity_at_ns)
            SELECT thread_id,thread_id,'a','ra',thread_id,'hash','lane','detached',1,1,
                '{{}}',1,'{{}}',thread_id,1,0,0,0 FROM threads WHERE escalation_source_run_id='ra';
            COMMIT;")).unwrap();
        (db, request)
    }
    let budget = OnlineBudget {
        side_effect_rows: 1_024,
        ..Default::default()
    };
    let (small, _) = populated(100);
    // These are deliberately excluded neighbors, not an oversized closure.
    assert_eq!(
        small.retention_online_closure("a", budget).unwrap(),
        OnlineOutcome::Ready(OnlineClosure {
            threads: vec!["a".into()],
            runs: vec!["ra".into()]
        })
    );
    let mut measurements = Vec::new();
    for count in [budget.side_effect_rows * 2, budget.side_effect_rows * 20] {
        let (db, request) = populated(count);
        let steps = Arc::new(AtomicUsize::new(0));
        let observed = steps.clone();
        db.conn
            .progress_handler(
                1,
                Some(move || {
                    observed.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        assert_eq!(
            db.retention_online_closure("a", budget).unwrap(),
            OnlineOutcome::Hold("SideEffectRowBudget")
        );
        db.conn.progress_handler(0, None::<fn() -> bool>).unwrap();
        measurements.push(steps.load(Ordering::Relaxed));
        assert_eq!(
            db.retention_online_prepare(&request, budget).unwrap(),
            OnlineOutcome::Hold("SideEffectRowBudget")
        );
        assert_hold(&db, &request, budget, "SideEffectRowBudget");
    }
    // Count SQLite work, not elapsed time. Ten times as many raw rows must not
    // turn into ten times as much work once the same fixed budget is exhausted.
    assert!(
        measurements[1] <= measurements[0] + 256,
        "VM steps: {measurements:?}"
    );
}

#[test]
fn future_reminder_on_family_member_blocks_online_confirmation_after_preflight() {
    use crate::reminders::*;
    let (db, mut req) = fixture();
    db.conn.execute("INSERT INTO threads(thread_id,parent_thread_id,archived,created_at_ns,updated_at_ns,source) VALUES('b','a',1,0,0,'host')",[]).unwrap();
    req.expected.threads.push("b".into());
    let mut member = req.input.threads[0].clone();
    member.thread_id = "b".into();
    req.input.threads.push(member);
    assert!(matches!(
        db.retention_online_prepare(&req, OnlineBudget::default())
            .unwrap(),
        OnlineOutcome::Ready(_)
    ));
    let request = NewReminder {
        project_id: "p".into(),
        thread_id: "b".into(),
        creator: ReminderCreator::Human,
        creation_key: "operation".into(),
        time: ReminderTime::Absolute(180 * NANOS_PER_DAY),
        body: "later".into(),
    };
    let r = crate::repo::reminders::create(&db.conn, &request, 0).unwrap();
    assert_hold(&db, &req, OnlineBudget::default(), "UndeliveredReminder");
    crate::repo::reminders::cancel(&db.conn, "p", "b", &r.id, true).unwrap();
    assert!(matches!(
        confirm(&db.conn, &req, OnlineBudget::default(), &Fence::default()).unwrap(),
        OnlineOutcome::Confirmed(_)
    ));
    // A second registration can't resurrect a tombstoned family member.
    assert!(crate::repo::reminders::create(&db.conn, &request, 0).is_err());
}

#[derive(Clone, Default)]
struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
/// The budget diagnostic lines the run wrote, one string per line.
fn over_lines<T>(run: impl FnOnce() -> T) -> (T, Vec<String>) {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish();
    let value = tracing::subscriber::with_default(subscriber, run);
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let lines = text
        .lines()
        .filter(|l| l.contains("online retention budget exceeded"))
        .map(str::to_owned)
        .collect();
    (value, lines)
}
/// A field of a diagnostic line: the text after `name=` up to the next space (`tally`, the
/// last field, runs to the end of the line).
fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = line.split_once(&format!(" {name}="))?.1;
    Some(if name == "tally" {
        rest
    } else {
        rest.split(' ').next().unwrap()
    })
}
fn assert_fields(line: &str, expected: &[(&str, &str)]) {
    for (name, value) in expected {
        assert_eq!(field(line, name), Some(*value), "{name}: {line}");
    }
}
#[derive(Clone, Copy)]
enum Entry {
    Closure,
    Prepare,
    Confirm,
}
impl Entry {
    fn stage(self) -> &'static str {
        match self {
            Self::Closure => "\"closure\"",
            Self::Prepare => "\"prepare\"",
            Self::Confirm => "\"confirm\"",
        }
    }
}
/// Runs one entry point with `budget`: it holds with `reason`, writes exactly one diagnostic
/// line, and (confirm) leaves no tombstone and no seal.
fn over_at(
    db: &Database,
    req: &OnlineRequest,
    budget: OnlineBudget,
    reason: &'static str,
    entry: Entry,
) -> String {
    let (outcome, lines) = over_lines(|| match entry {
        Entry::Closure => db.retention_online_closure(&req.seed, budget).unwrap(),
        Entry::Prepare => db.retention_online_prepare(req, budget).unwrap(),
        Entry::Confirm => {
            let fence = Fence::default();
            let outcome = confirm(&db.conn, req, budget, &fence).unwrap();
            assert!(db.tombstones().unwrap().is_empty());
            assert_eq!(fence.published.load(Ordering::SeqCst), 0);
            assert_eq!(fence.seals.load(Ordering::SeqCst), 0);
            assert_eq!(fence.attempts.load(Ordering::SeqCst), 0);
            outcome
        }
    });
    assert_eq!(outcome, OnlineOutcome::Hold(reason));
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = lines.into_iter().next().unwrap();
    assert_fields(
        &line,
        &[
            ("thread", "\"a\""),
            ("stage", entry.stage()),
            ("reason", &format!("\"{reason}\"")),
        ],
    );
    line
}
#[test]
fn an_exceeded_budget_writes_one_line_with_its_limit_and_use_at_every_entry() {
    let (db, req) = fixture();
    let all = [Entry::Closure, Entry::Prepare, Entry::Confirm];
    type Case<'a> = (OnlineBudget, &'a str, [(&'a str, String); 5]);
    let mut cases: Vec<Case> = Vec::new();
    let text = |s: &str| format!("\"{s}\"");
    cases.push((
        OnlineBudget {
            members: 1,
            ..Default::default()
        },
        "ClosureMemberBudget",
        [
            ("table", text("closure")),
            ("key", text("members")),
            ("limit", "1".into()),
            ("used", "2".into()), // `a` and `ra`
            ("tally", "[]".into()),
        ],
    ));
    cases.push((
        OnlineBudget {
            edges: 1,
            ..Default::default()
        },
        "ClosureEdgeBudget",
        [
            ("table", text("thread")),
            ("key", text("edges")),
            ("limit", "1".into()),
            ("used", "1".into()),
            ("tally", "[]".into()),
        ],
    ));
    cases.push((
        OnlineBudget {
            side_effect_rows: 0,
            ..Default::default()
        },
        "SideEffectRowBudget",
        [
            ("table", text("threads")),
            ("key", text("root_run_id")),
            ("limit", "0".into()),
            ("used", "1".into()),
            ("tally", "[(\"threads\", \"root_run_id\", 1)]".into()),
        ],
    ));
    // The size one `threads` row is charged: 128 plus the length of every column.
    let columns: Vec<String> = db
        .conn
        .prepare("PRAGMA table_info(threads)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let sum = columns
        .iter()
        .map(|c| format!("COALESCE(octet_length(\"{c}\"),0)"))
        .collect::<Vec<_>>()
        .join("+");
    let charged: u64 = db
        .conn
        .query_row(
            &format!("SELECT 128+{sum} FROM threads WHERE thread_id='a'"),
            [],
            |r| r.get(0),
        )
        .unwrap();
    // A member ID above the limit stops the closure before any row is metered.
    cases.push((
        OnlineBudget {
            side_effect_bytes: 1,
            ..Default::default()
        },
        "SideEffectByteBudget",
        [
            ("table", text("closure")),
            ("key", text("member_id")),
            ("limit", "1".into()),
            ("used", "2".into()), // `ra`
            ("tally", "[]".into()),
        ],
    ));
    cases.push((
        OnlineBudget {
            side_effect_bytes: 2,
            ..Default::default()
        },
        "SideEffectByteBudget",
        [
            ("table", text("threads")),
            ("key", text("root_run_id")),
            ("limit", "2".into()),
            ("used", charged.to_string()),
            ("tally", "[(\"threads\", \"root_run_id\", 1)]".into()),
        ],
    ));
    for (budget, reason, expected) in &cases {
        for entry in all {
            let line = over_at(&db, &req, *budget, reason, entry);
            for (name, value) in expected {
                assert_eq!(field(&line, name), Some(value.as_str()), "{line}");
            }
        }
    }
    assert_fields(
        &over_at(
            &db,
            &req,
            OnlineBudget {
                edges: 1,
                ..Default::default()
            },
            "ClosureEdgeBudget",
            Entry::Closure,
        ),
        &[("step", "Some(1)")],
    );

    // check() runs only at prepare and confirm. Counted by its meter: the member thread, its
    // run's `thread_runs` rows by both keys, and the task.
    db.conn.execute("INSERT INTO tasks(id,status,created_at_ns,updated_at_ns,parent_run_id) VALUES('t','completed',0,0,'ra')",[]).unwrap();
    for entry in [Entry::Prepare, Entry::Confirm] {
        let line = over_at(
            &db,
            &req,
            OnlineBudget {
                tasks: 0,
                ..Default::default()
            },
            "TaskBudget",
            entry,
        );
        assert_fields(
            &line,
            &[
                ("table", "\"tasks\""),
                ("key", "\"parent_run_id\""),
                ("limit", "0"),
                ("used", "1"),
                (
                    "tally",
                    "[(\"tasks\", \"parent_run_id\", 1), (\"thread_runs\", \"run_id\", 1), \
                     (\"thread_runs\", \"thread_id\", 1), (\"threads\", \"thread_id\", 1)]",
                ),
            ],
        );
    }
}
#[test]
fn a_hold_that_is_not_a_budget_writes_no_budget_line() {
    let (db, mut req) = fixture();
    req.input.now_ns -= 1;
    let (outcome, lines) =
        over_lines(|| db.retention_online_prepare(&req, OnlineBudget::default()));
    assert_eq!(outcome.unwrap(), OnlineOutcome::Hold("MemberNotDue"));
    req.input.now_ns += 1;
    req.input.threads[0].pinned = true;
    let (outcome, more) = over_lines(|| db.retention_online_prepare(&req, OnlineBudget::default()));
    assert_eq!(outcome.unwrap(), OnlineOutcome::Hold("Pinned"));
    assert!(lines.is_empty() && more.is_empty(), "{lines:?} {more:?}");
}
#[test]
fn a_decision_budget_logs_every_limit_and_what_was_read_but_no_single_limit() {
    let (db, mut req) = fixture();
    // 32 runs of the family, each with 16 recent events of 4,100 bytes: the decode budget
    // (2,097,152 bytes) runs out at the 512th row, 512 x 4,100 = 2,099,200.
    let kind: event_bus::EventKind = event_bus::LifecycleEvent::AgentRunStateChanged {
        run_id: String::new(),
        from: event_bus::AgentRunPhase::Waiting,
        to: event_bus::AgentRunPhase::Stopped,
        reason: None,
        waiting: None,
    }
    .into();
    let mut payload = serde_json::to_string(&kind).unwrap();
    payload.push_str(&" ".repeat(4_100 - payload.len()));
    for i in 0..32 {
        db.conn
            .execute(
                "INSERT INTO thread_runs VALUES(?1,'a',?1,0)",
                [format!("run-{i}")],
            )
            .unwrap();
        for _ in 0..16 {
            db.conn.execute("INSERT INTO events(schema_version,monotonic_ns,kind,subkind,run_id,wall_clock_ns,payload) VALUES(1,0,'Lifecycle','AgentRunStateChanged',?1,?2,?3)",
                rusqlite::params![format!("run-{i}"), 6 * NANOS_PER_DAY, payload]).unwrap();
        }
    }
    let OnlineOutcome::Ready(closure) = db
        .retention_online_closure("a", OnlineBudget::default())
        .unwrap()
    else {
        panic!("the family fits the closure budget");
    };
    assert_eq!(closure.runs.len(), 33);
    req.expected = closure;
    for entry in [Entry::Prepare, Entry::Confirm] {
        let line = over_at(
            &db,
            &req,
            OnlineBudget::default(),
            "ActivityProbeBudget",
            entry,
        );
        assert_fields(
            &line,
            &[
                ("table", "\"decision\""),
                ("key", "\"ActivityProbeBudget\""),
                ("family_entries_limit", "1024"),
                ("tail_rows_per_run_limit", "16"),
                ("tail_rows_limit", "512"),
                ("goal_decodes_limit", "128"),
                ("decode_bytes_limit", "2097152"),
                ("tail_rows", "512"),
                ("decode_bytes", "2099200"),
                ("goal_decodes", "0"),
                (
                    "tally",
                    "[(\"thread_runs\", \"run_id\", 33), (\"thread_runs\", \"thread_id\", 33), \
                     (\"threads\", \"thread_id\", 1)]",
                ),
            ],
        );
        assert!(
            field(&line, "statements")
                .unwrap()
                .parse::<usize>()
                .unwrap()
                > 0
        );
        assert!(field(&line, "limit").is_none() && field(&line, "used").is_none());
    }
}
