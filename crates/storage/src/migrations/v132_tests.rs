use rusqlite::Connection;

use super::*;

const TABLES: [&str; 4] = [
    "github_poll_state",
    "github_scan_state",
    "github_notices",
    "github_wake_slots",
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
    apply_up_to(&db, 132);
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

// Given: a v131 database
// When: v132 is applied and then undone
// Then: only the four GitHub polling tables and their indexes and triggers were added, and
//       the undo restores the v131 objects
#[test]
fn v132_is_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 131);
    let before = objects(&db);

    apply_up_to(&db, 132);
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

    db.execute_batch(include_str!("../../undo/undo_v132.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
}

// Given: the v132 schema
// Then: the tables hold exactly these columns, none of which can hold a title, body,
//       comment, author name or URL
#[test]
fn schema_has_no_external_text_columns() {
    let db = migrated();
    let columns = |table: &str| -> Vec<String> {
        db.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        columns("github_notices"),
        [
            "seq",
            "notice_id",
            "binding_key",
            "intake_thread",
            "generation",
            "repo",
            "kind",
            "number",
            "created_at",
            // For judging the binding's lists only; never delivered.
            "author_login",
            "state",
            "receipt_prompt_id",
            "state_at_ns",
        ]
    );
    assert_eq!(
        columns("github_poll_state"),
        [
            "binding_key",
            "round_seq",
            "delivered_round_seq",
            "rotation"
        ]
    );
    assert_eq!(
        columns("github_scan_state"),
        ["binding_key", "repo", "kind", "cursor"]
    );
    assert_eq!(
        columns("github_wake_slots"),
        [
            "claim_id",
            "binding_key",
            "run_id",
            "round_seq",
            "claimed_at_ns"
        ]
    );
}

fn notice(
    db: &Connection,
    seq: &str,
    id: &str,
    state: &str,
    receipt: &str,
) -> rusqlite::Result<usize> {
    db.execute(
        &format!(
            "INSERT INTO github_notices(seq,notice_id,binding_key,intake_thread,generation,repo,\
             kind,number,state,receipt_prompt_id,state_at_ns) \
             VALUES ({seq},'{id}','a','t',1,'o/r','issue',1,'{state}',{receipt},1)"
        ),
        [],
    )
}

// Given: the v132 schema
// When: a sequence number that is not an integer is written
// Then: SQLite refuses it, so delivery order cannot be damaged
#[test]
fn seq_column_refuses_non_integer() {
    let db = migrated();
    for seq in ["'one'", "1.5", "x'01'"] {
        assert!(
            notice(&db, seq, "gnot-1", "pending", "NULL").is_err(),
            "{seq}"
        );
    }
    notice(&db, "NULL", "gnot-1", "pending", "NULL").unwrap();
}

// Given: the v132 schema
// When: a receipt that is not the row's own prefixed notice ID is written, or the state and
//       the receipt disagree
// Then: the row is refused
#[test]
fn receipt_must_equal_prefixed_notice_id() {
    let db = migrated();
    for (state, receipt) in [
        ("adopted", "'github-notice:gnot-other'"),
        ("adopted", "'gnot-1'"),
        ("adopted", "NULL"),
        ("pending", "'github-notice:gnot-1'"),
        ("obsolete", "'github-notice:gnot-1'"),
    ] {
        assert!(
            notice(&db, "NULL", "gnot-1", state, receipt).is_err(),
            "{state} {receipt}"
        );
    }
    notice(&db, "NULL", "gnot-1", "adopted", "'github-notice:gnot-1'").unwrap();
    notice(&db, "NULL", "gnot-2", "obsolete", "NULL").unwrap();
    assert!(
        notice(&db, "NULL", "gnot-2", "pending", "NULL").is_err(),
        "one row per notice"
    );
}

// Given: the v132 schema
// When: impossible poll, scan and slot values are written
// Then: they are refused and well-formed rows are accepted
#[test]
fn constraints_refuse_impossible_rows() {
    let db = migrated();
    let insert = |table: &str, values: &str| {
        db.execute(&format!("INSERT INTO {table} VALUES ({values})"), [])
    };
    for impossible in ["'a',0,1,0", "'a',-1,-1,0", "'a',1,0,'x'", "'',1,0,0"] {
        assert!(
            insert("github_poll_state", impossible).is_err(),
            "{impossible}"
        );
    }
    for impossible in [
        "'a','O/r','issue',NULL",
        "'a','o/r','release',NULL",
        "'a','o/r','issue',''",
        "'a','o/r','issue','a b'",
        "'a','o/r','issue','a\"b'",
    ] {
        assert!(
            insert("github_scan_state", impossible).is_err(),
            "{impossible}"
        );
    }
    insert("github_scan_state", "'a','o/r','issue','Y3Vyc29yOjE=_-/+'").unwrap();
    insert("github_scan_state", "'a','o/r','discussion',NULL").unwrap();
    for impossible in [
        "'c',x'61','run',1,1",
        "'c','','run',1,1",
        "'c','a','run',1,0",
        "'c','a','run',1,'now'",
    ] {
        assert!(
            insert("github_wake_slots", impossible).is_err(),
            "{impossible}"
        );
    }
    insert("github_wake_slots", "'c',NULL,'run',1,1").unwrap();
}

// Given: a deleted thread
// When: a notice is written for it
// Then: the tombstone fence refuses it
#[test]
fn notices_of_a_deleted_thread_are_refused() {
    let db = migrated();
    db.execute(
        "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('t','f',1)",
        [],
    )
    .unwrap();

    assert!(notice(&db, "NULL", "gnot-1", "pending", "NULL").is_err());
}
