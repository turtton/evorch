use super::apply_up_to;
use rusqlite::Connection;

type Object = (String, String, String, Option<String>);

const TABLES: [&str; 2] = ["github_binding_state", "github_intake_state"];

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

// Given: a v130 database
// When: v131 is applied and undone
// Then: only the two GitHub tables and their indices appear and disappear, the counters
// start at zero and no binding row exists
#[test]
fn v131_is_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 130).unwrap();
    let before = objects(&db);

    apply_up_to(&db, 131).unwrap();
    let (added, kept): (Vec<_>, Vec<_>) = objects(&db)
        .into_iter()
        .partition(|(_, _, table, _)| TABLES.contains(&table.as_str()));
    assert_eq!(kept, before);
    assert!(
        added
            .iter()
            .any(|(_, name, ..)| name == "github_binding_state_thread")
    );
    let counters: (i64, i64, i64) = db
        .query_row(
            "SELECT id,last_generation,last_revision FROM github_intake_state",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(counters, (1, 0, 0));
    let bindings: i64 = db
        .query_row("SELECT count(*) FROM github_binding_state", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(bindings, 0);

    db.execute_batch(include_str!("../../undo/undo_v131.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
}

// Given: a v131 database
// When: a row with a wrong type, a zero counter value or an impossible flag is written
// Then: it is refused and a well-formed row is accepted once
#[test]
fn constraints_refuse_impossible_rows() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 131).unwrap();
    let row = |values: &str| {
        db.execute(
            &format!(
                "INSERT INTO github_binding_state(binding_key,project_root,intake_thread,\
                 generation,config_revision,config_fp,removed) VALUES ({values})"
            ),
            [],
        )
    };
    for impossible in [
        "NULL,'/p',NULL,1,1,'fp',0",
        "'','/p',NULL,1,1,'fp',0",
        "x'61','/p',NULL,1,1,'fp',0",
        "'a',x'2f',NULL,1,1,'fp',0",
        "'a','/p',x'74',1,1,'fp',0",
        "'a','/p',NULL,0,1,'fp',0",
        "'a','/p',NULL,'one',1,'fp',0",
        "'a','/p',NULL,1,0,'fp',0",
        "'a','/p',NULL,1,1.5,'fp',0",
        "'a','/p',NULL,1,1,x'66',0",
        "'a','/p',NULL,1,1,'fp',2",
    ] {
        assert!(row(impossible).is_err(), "{impossible}");
    }
    row("'a','/p',NULL,1,1,'fp',0").unwrap();
    assert!(row("'a','/p',NULL,2,2,'fp',0").is_err(), "one per key");

    for impossible in [
        "UPDATE github_intake_state SET last_generation = -1",
        "UPDATE github_intake_state SET last_revision = 'many'",
        "INSERT INTO github_intake_state VALUES (2,0,0)",
    ] {
        assert!(db.execute(impossible, []).is_err(), "{impossible}");
    }
}
