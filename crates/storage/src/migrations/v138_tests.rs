use rusqlite::Connection;

use super::*;

const TABLE: &str = "github_comment_attempts";

/// The schema version of the migration, from its place in the list.
fn version() -> usize {
    let sql = include_str!("v138.sql");
    MIGRATIONS
        .iter()
        .position(|migration| *migration == sql)
        .unwrap()
        + 1
}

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

// Given: a database without the comment ledger
// When: the migration is applied and then undone
// Then: only the empty ledger was added, and the undo restores the earlier objects
#[test]
fn v138_is_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, version() - 1);
    let before = objects(&db);

    apply_up_to(&db, version());
    let (added, kept): (Vec<_>, Vec<_>) = objects(&db)
        .into_iter()
        .partition(|(_, _, table, _)| table == TABLE);
    assert_eq!(kept, before);
    assert!(!added.is_empty());
    let rows: i64 = db
        .query_row(&format!("SELECT count(*) FROM {TABLE}"), [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0);

    db.execute_batch(include_str!("../../undo/undo_v138.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
}

// Given: the ledger
// Then: it holds exactly these columns, none of which can hold a body, author, title or URL
#[test]
fn ledger_has_no_text_columns() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, version());
    let columns: Vec<String> = db
        .prepare(&format!("SELECT name FROM pragma_table_info('{TABLE}')"))
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        columns,
        [
            "attempt_id",
            "binding_key",
            "generation",
            "config_revision",
            "repo",
            "kind",
            "number",
            "body_sha256",
            "state",
            "core_epoch",
            "started_at",
            "settled_at",
        ]
    );
}
