use super::apply_up_to;
use rusqlite::Connection;

type Object = (String, String, String, Option<String>);

const TABLE: &str = "cloud_dispatches";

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

fn row_counts(db: &Connection, objects: &[Object]) -> Vec<(String, i64)> {
    objects
        .iter()
        .filter(|(kind, ..)| kind == "table")
        .map(|(_, name, ..)| {
            let count = db
                .query_row(&format!("SELECT count(*) FROM \"{name}\""), [], |row| {
                    row.get(0)
                })
                .unwrap();
            (name.clone(), count)
        })
        .collect()
}

// Given: a v126 database with a cloud binding
// When: v127 is applied and undone
// Then: only the dispatch table with its three triggers appears and disappears; every other
// object and row stays as it was
#[test]
fn the_cloud_dispatch_journal_is_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 126).unwrap();
    db.execute_batch(
        "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns)
         VALUES ('t','l','fly','/work/project',1);",
    )
    .unwrap();
    let before = objects(&db);
    let counts = row_counts(&db, &before);

    apply_up_to(&db, 127).unwrap();
    let (added, kept): (Vec<_>, Vec<_>) = objects(&db)
        .into_iter()
        .partition(|(_, _, table, _)| table == TABLE);
    assert_eq!(kept, before);
    assert_eq!(row_counts(&db, &kept), counts);
    let names = |wanted: &str| {
        added
            .iter()
            .filter(|(kind, ..)| kind == wanted)
            .map(|(_, name, ..)| name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names("table"), [TABLE]);
    assert_eq!(
        names("trigger"),
        ["admit", "immutable", "kept"].map(|what| format!("{TABLE}_{what}"))
    );
    for (kind, _, _, sql) in &added {
        match kind.as_str() {
            "table" => assert!(sql.as_deref().unwrap().ends_with("WITHOUT ROWID")),
            // No index beyond the ones the keys create.
            "index" => assert_eq!(sql, &None),
            _ => assert_eq!(kind, "trigger"),
        }
    }

    db.execute_batch(include_str!("../../undo/undo_v127.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
    assert_eq!(row_counts(&db, &before), counts);
}
