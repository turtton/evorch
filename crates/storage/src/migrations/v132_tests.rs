use super::apply_up_to;
use crate::cloud_ledger::{DestroyOrigin, DestroyRead};
use crate::repo::cloud_ledger::destroy::ownership;
use rusqlite::{Connection, types::Value};

type Object = (String, String, String, Option<String>);

const ADDED: [&str; 4] = [
    "cloud_env_uses",
    "cloud_env_uses_admit",
    "cloud_env_uses_kept",
    "cloud_env_uses_update",
];
const CHANGED: [&str; 2] = ["cloud_destroy_ops", "cloud_destroy_ops_admit"];

fn objects(db: &Connection) -> Vec<Object> {
    db.prepare("SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn without(objects: &[Object], names: &[&str]) -> Vec<Object> {
    objects
        .iter()
        .filter(|(_, name, ..)| !names.contains(&name.as_str()))
        .cloned()
        .collect()
}

fn destroy_rows(db: &Connection) -> Vec<Vec<Value>> {
    let mut statement = db
        .prepare("SELECT * FROM cloud_destroy_ops ORDER BY op_id")
        .unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// A v131 database with a close's destroy, a human's destroy and a destroy row that no build
/// can write.
fn v131_with_destroys() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 131).unwrap();
    db.execute_batch(
        "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns)
         VALUES ('t','l','fly','/work/project',1),
           ('u','m','fly','/work/project',1);
         INSERT INTO cloud_restores VALUES (1,1);
         INSERT INTO cloud_incarnations VALUES ('t',1,'fly','env-t',1,1),
           ('u',1,'fly','env-u',1,1);
         UPDATE cloud_environments SET destroy_requested_at_ns=1 WHERE thread_id='t';
         INSERT INTO cloud_destroy_ops VALUES
           (1,'lane','fly','env-t','t',1,'lane_close',NULL,NULL,1,1),
           (2,'lane','fly','env-u','u',1,'human','cli','c',1,1);
         INSERT INTO cloud_destroy_outcomes VALUES (1,'unknown',1);",
    )
    .unwrap();
    let admit: String = db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='cloud_destroy_ops_admit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    db.execute_batch(
        "DROP TRIGGER cloud_destroy_ops_admit;
         PRAGMA ignore_check_constraints=ON;
         INSERT INTO cloud_destroy_ops VALUES
           (3,'lane','fly','BAD','v',1,'human','cli','c',1,1);
         PRAGMA ignore_check_constraints=OFF;",
    )
    .unwrap();
    db.execute_batch(&admit).unwrap();
    db
}

// S1
// Given: a v131 database with healthy destroy rows and a broken one
// When: v132 is applied and undone
// Then: only the use table, its triggers, one column and the admission trigger change; the
// rows stay, healthy ones read as before and the broken one stays unreadable
#[test]
fn v132_keeps_destroy_rows_and_is_removable() {
    let db = v131_with_destroys();
    let before = objects(&db);
    let rows = destroy_rows(&db);

    apply_up_to(&db, 132).unwrap();
    let after = objects(&db);
    assert_eq!(
        without(&after, &[ADDED.as_slice(), &CHANGED].concat()),
        without(&before, &CHANGED)
    );
    let added: Vec<&str> = after
        .iter()
        .map(|(_, name, ..)| name.as_str())
        .filter(|name| ADDED.contains(name))
        .collect();
    assert_eq!(added.len(), ADDED.len(), "{added:?}");
    let table = after
        .iter()
        .find(|(_, name, ..)| name == "cloud_env_uses")
        .and_then(|(.., sql)| sql.as_deref())
        .unwrap();
    assert!(table.ends_with("WITHOUT ROWID"), "{table}");
    let extended: Vec<Vec<Value>> = rows
        .iter()
        .map(|row| row.iter().cloned().chain([Value::Null]).collect())
        .collect();
    assert_eq!(destroy_rows(&db), extended);

    let reads = ownership(&db).unwrap().destroys;
    let origin = |wanted: u64| {
        reads.iter().find_map(|read| match read {
            DestroyRead::Readable(record) if record.op_id == wanted => Some(&record.origin),
            _ => None,
        })
    };
    assert_eq!(origin(1), Some(&DestroyOrigin::LaneClose));
    assert!(matches!(origin(2), Some(DestroyOrigin::Human(_))));
    assert_eq!(reads.len(), 3);
    assert!(
        reads
            .iter()
            .any(|read| matches!(read, DestroyRead::Unreadable { op_id: Some(3), .. }))
    );

    db.execute_batch(include_str!("../../undo/undo_v132.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
    assert_eq!(destroy_rows(&db), rows);
}
