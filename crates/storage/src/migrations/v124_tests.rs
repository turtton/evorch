use super::apply_up_to;
use rusqlite::Connection;

type Object = (String, String, String, Option<String>);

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

// Given: a v123 database with rows
// When: v124 is applied and undone
// Then: only the ledger with its four triggers appears and disappears; every other object and
// row stays as it was
#[test]
fn the_cloud_environment_ledger_is_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 123).unwrap();
    db.execute_batch(
        "INSERT INTO threads(thread_id,created_at_ns,updated_at_ns,source) VALUES ('t',1,1,'runtime');
         INSERT INTO events(schema_version,monotonic_ns,wall_clock_ns,kind,subkind,run_id,payload)
         VALUES (1,0,0,'Message','MessageCompleted','r','{}');",
    )
    .unwrap();
    let before = objects(&db);
    let counts = row_counts(&db, &before);

    apply_up_to(&db, 124).unwrap();
    let after = objects(&db);
    let (added, kept): (Vec<_>, Vec<_>) = after
        .into_iter()
        .partition(|(_, _, table, _)| table == "cloud_environments");
    assert_eq!(kept, before);
    assert_eq!(row_counts(&db, &kept), counts);
    let names = |wanted: &str| {
        added
            .iter()
            .filter(|(kind, ..)| kind == wanted)
            .map(|(_, name, ..)| name.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(names("table"), ["cloud_environments"]);
    assert_eq!(
        names("trigger"),
        [
            "cloud_environments_binding_immutable",
            "cloud_environments_destroy_request_kept",
            "cloud_environments_kept",
            "cloud_environments_no_replace",
        ]
    );
    for (kind, name, _, sql) in &added {
        match kind.as_str() {
            "table" => assert!(sql.as_deref().unwrap().ends_with("WITHOUT ROWID")),
            "index" => {
                assert!(name.starts_with("sqlite_autoindex_cloud_environments_"));
                assert_eq!(sql, &None);
            }
            _ => assert_eq!(kind, "trigger"),
        }
    }

    db.execute_batch(include_str!("../../undo/undo_v124.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
    assert_eq!(row_counts(&db, &before), counts);
}
