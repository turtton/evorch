use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

fn expansion_cost(unrelated: usize) -> [u64; 2] {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::StorageConfig {
        db_path: dir.path().join("closure.db"),
        ..Default::default()
    };
    drop(crate::Database::open_unchecked(&config).unwrap());
    let mut c = Connection::open(&config.db_path).unwrap();
    c.pragma_update(None, "foreign_keys", true).unwrap();
    let tx = c.transaction().unwrap();
    tx.execute(
        "INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,parent_run_id,status)
         VALUES ('request',1,'test','test','child','parent','ok')",
        [],
    )
    .unwrap();
    // Populate the real ledger/indexes, but no neighbors of the expanded runs.
    // Metadata payloads are opaque to closure traversal.
    tx.execute(
        "WITH RECURSIVE n(i) AS (
          SELECT 1 WHERE 1<=?1 UNION ALL SELECT i+1 FROM n WHERE i<?1
         )
         INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,
          request_hash,scope,policy,management_revision,brief_json,brief_revision,start_seed,
          root_run_id,generation,created_at_ns,updated_at_ns,last_activity_at_ns)
         SELECT 'lane-'||i,'thread-'||i,'origin','origin-run','key-'||i,
          'hash','lane','detached',1,'{}',1,'seed','run-'||i,1,1,1,1 FROM n",
        [i64::try_from(unrelated).unwrap()],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth)
         SELECT root_run_id,thread_id,root_run_id,0 FROM lanes",
        [],
    )
    .unwrap();
    tx.commit().unwrap();
    let mut costs = [0; 2];
    for (index, (run, expected)) in [("parent", "child"), ("child", "parent")]
        .into_iter()
        .enumerate()
    {
        let steps = Arc::new(AtomicU64::new(0));
        let count = steps.clone();
        c.progress_handler(
            1,
            Some(move || {
                count.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
        let mut neighbors = Vec::new();
        let mut edges = 0;
        let result = expand_node(
            &c,
            NodeKind::Run,
            run,
            Position::default(),
            &mut edges,
            u64::MAX,
            &mut |neighbor| {
                neighbors.push(neighbor);
                Ok(true)
            },
        )
        .unwrap();
        c.progress_handler(0, None::<fn() -> bool>).unwrap();
        assert_eq!(result, Expansion::Done);
        assert_eq!(neighbors, [Neighbor::Run(expected.into())]);
        costs[index] = steps.load(Ordering::Relaxed);
    }
    costs
}

#[test]
fn usage_provenance_exclusion_does_not_scan_unrelated_lanes_in_either_direction() {
    let small = expansion_cost(0);
    let large = expansion_cost(20_000);
    assert!(small.into_iter().all(|steps| steps > 0));
    assert_eq!(
        large, small,
        "A bounded node expansion must not materialize unrelated lane roots or members"
    );
}

/// VM steps of the first retention page of the ledger step that lists a run's children
/// (`RUN_STEPS[6]`), with `requests` rows under the same parent.
fn first_child_page_cost(requests: usize) -> u64 {
    let Step::Paged(sql, _) = RUN_STEPS[6] else {
        panic!("RUN_STEPS[6] is the usage ledger's child step");
    };
    assert!(sql.contains("FROM usage_requests"), "{sql}");
    let db = crate::Database::open_in_memory().unwrap();
    let tx = db.conn.unchecked_transaction().unwrap();
    for request in 0..requests {
        tx.execute(
            "INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,parent_run_id,status)
             VALUES (?1,1,'test','test',?2,'parent','ok')",
            rusqlite::params![format!("request-{request}"), format!("child-{}", request % 7)],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let plan: Vec<String> = db
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(rusqlite::params!["parent", 0, 1], |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        !plan.iter().any(|step| step.contains("TEMP B-TREE")),
        "paging by rowid must not sort: {plan:?}"
    );
    let steps = Arc::new(AtomicU64::new(0));
    let count = steps.clone();
    db.conn
        .progress_handler(
            1,
            Some(move || {
                count.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let page: Vec<(i64, String)> = db
        .conn
        .prepare(sql)
        .unwrap()
        .query_map(rusqlite::params!["parent", 0, 1], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    db.conn.progress_handler(0, None::<fn() -> bool>).unwrap();
    assert_eq!(page.len(), 1);
    steps.load(Ordering::Relaxed)
}

#[test]
fn a_fixed_retention_page_of_ledger_children_does_not_follow_the_number_of_requests() {
    let few = first_child_page_cost(10);
    let many = first_child_page_cost(5_000);
    assert!(few > 0, "the profiler must observe the page");
    assert_eq!(
        many, few,
        "the page must stop at its limit, not scan the parent"
    );
}
