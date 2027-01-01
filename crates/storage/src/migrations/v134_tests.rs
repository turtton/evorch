use rusqlite::Connection;

use super::*;

const TABLES: [&str; 4] = [
    "github_candidate_routes",
    "github_candidates",
    "github_candidate_receipts",
    "github_candidate_budget",
];

fn apply_up_to(db: &Connection, last: usize) {
    let applied: usize = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    for (index, sql) in MIGRATIONS.iter().take(last).enumerate().skip(applied) {
        let version = index + 1;
        db.execute_batch(sql)
            .unwrap_or_else(|error| panic!("migration v{version}: {error}"));
        db.pragma_update(None, "user_version", version).unwrap();
    }
}

fn migrated() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 134);
    db
}

fn objects(db: &Connection) -> Vec<(String, String, String, Option<String>)> {
    db.prepare("SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

// Given: a v133 database
// When: v134 is applied and then undone
// Then: only the four candidate tables with their indexes and triggers were added, and the
//       undo restores the v133 objects
#[test]
fn v134_is_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 133);
    let before = objects(&db);

    apply_up_to(&db, 134);
    let (added, kept): (Vec<_>, Vec<_>) = objects(&db)
        .into_iter()
        .partition(|(_, _, table, _)| TABLES.contains(&table.as_str()));
    assert_eq!(kept, before);
    assert!(!added.is_empty());
    for table in TABLES {
        let rows: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }

    db.execute_batch(include_str!("../../undo/undo_v134.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
}

fn candidate(
    db: &Connection,
    id: &str,
    state: &str,
    summary: &str,
    reserved: &str,
    outcome: &str,
) -> rusqlite::Result<usize> {
    db.execute(
        &format!(
            "INSERT INTO github_candidates(candidate_id,binding_key,project_key,intake_thread,\
             intake_run_id,generation,route_revision,lead_thread,repo,kind,number,summary,state,\
             reserved_epoch,reserved_core,outcome,enqueued_at_ns,state_at_ns) \
             VALUES ('{id}','a','p','t','r',1,1,'l','o/r','issue',{number},{summary},'{state}',\
             {reserved},{outcome},1,1)",
            number = id.len(),
        ),
        [],
    )
}

// Given: the v134 schema
// When: a row keeps a summary after it stopped waiting, reserves without a core and an epoch,
//       or records an outcome before delivery
// Then: it is refused and the well-formed rows are accepted
#[test]
fn summary_only_on_waiting_rows() {
    let db = migrated();
    for (state, summary, reserved, outcome) in [
        ("delivered", "'s'", "NULL,NULL", "NULL"),
        ("retired", "'s'", "NULL,NULL", "NULL"),
        ("reserved", "'s'", "NULL,NULL", "NULL"),
        ("reserved", "'s'", "1,NULL", "NULL"),
        ("queued", "'s'", "1,'core'", "NULL"),
        ("queued", "'s'", "NULL,NULL", "'accepted'"),
        ("delivered", "NULL", "NULL,NULL", "'seen'"),
    ] {
        assert!(
            candidate(&db, "x", state, summary, reserved, outcome).is_err(),
            "{state} {summary} {reserved} {outcome}"
        );
    }
    let long = format!("'{}'", "é".repeat(401));
    assert!(candidate(&db, "x", "queued", &long, "NULL,NULL", "NULL").is_err());
    candidate(&db, "a", "queued", "'s'", "NULL,NULL", "NULL").unwrap();
    candidate(&db, "ab", "reserved", "'s'", "1,'core'", "NULL").unwrap();
    candidate(&db, "abc", "delivered", "NULL", "NULL,NULL", "'accepted'").unwrap();
    candidate(&db, "abcd", "retired", "NULL", "NULL,NULL", "NULL").unwrap();
}

// Given: a stored receipt
// When: it is updated
// Then: the trigger refuses it
#[test]
fn receipts_are_append_only() {
    let db = migrated();
    db.execute(
        "INSERT INTO github_candidate_receipts VALUES ('c','l','r',1,1,1)",
        [],
    )
    .unwrap();

    let refused = db.execute(
        "UPDATE github_candidate_receipts SET lead_run_id='other'",
        [],
    );

    assert!(refused.unwrap_err().to_string().contains("append-only"));
}

// Given: a deleted thread
// When: a candidate of it is written
// Then: the tombstone fence refuses it
#[test]
fn candidates_of_a_deleted_thread_are_refused() {
    let db = migrated();
    db.execute(
        "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('t','f',1)",
        [],
    )
    .unwrap();

    assert!(candidate(&db, "a", "queued", "'s'", "NULL,NULL", "NULL").is_err());
}
