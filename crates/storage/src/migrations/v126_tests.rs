use super::apply_up_to;
use rusqlite::Connection;

type Object = (String, String, String, Option<String>);

const TABLES: [&str; 3] = [
    "cloud_destroy_ops",
    "cloud_destroy_outcomes",
    "cloud_env_ends",
];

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

// Given: a v125 database with a cloud binding and a cloud start record
// When: v126 is applied and undone
// Then: only the three record tables with their nine triggers and one index appear and
// disappear; every other object and row stays as it was
#[test]
fn the_cloud_destroy_and_end_records_are_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 125).unwrap();
    db.execute_batch(
        "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns)
         VALUES ('t','l','fly','/work/project',1);
         INSERT INTO cloud_restores VALUES (1,1);
         INSERT INTO cloud_incarnations VALUES ('t',1,'fly','env',1,1);
         INSERT INTO cloud_start_ops VALUES (7,'t',1,'create','fly','env','/work/project',1,1);",
    )
    .unwrap();
    let before = objects(&db);
    let counts = row_counts(&db, &before);

    apply_up_to(&db, 126).unwrap();
    let (added, kept): (Vec<_>, Vec<_>) = objects(&db)
        .into_iter()
        .partition(|(_, _, table, _)| TABLES.contains(&table.as_str()));
    assert_eq!(kept, before);
    assert_eq!(row_counts(&db, &kept), counts);
    let names = |wanted: &str| {
        added
            .iter()
            .filter(|(kind, ..)| kind == wanted)
            .map(|(_, name, ..)| name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names("table"), TABLES);
    assert_eq!(names("index"), ["cloud_destroy_ops_auto_once"]);
    let mut triggers: Vec<String> = TABLES
        .iter()
        .flat_map(|table| ["admit", "immutable", "kept"].map(|what| format!("{table}_{what}")))
        .collect();
    triggers.sort();
    assert_eq!(names("trigger"), triggers);
    for (kind, _, _, sql) in &added {
        if kind == "table" {
            assert!(sql.as_deref().unwrap().ends_with("WITHOUT ROWID"));
        }
    }

    db.execute_batch(include_str!("../../undo/undo_v126.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
    assert_eq!(row_counts(&db, &before), counts);
}
