use super::apply_up_to;
use rusqlite::Connection;

type Object = (String, String, String, Option<String>);

const TABLES: [&str; 2] = ["user_question_refs", "user_question_supersessions"];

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

fn question(db: &Connection, id: &str, answered: bool) {
    let payload = if answered {
        r#"{"answer":"yes"}"#
    } else {
        "{}"
    };
    db.execute(
        "INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload,answered) \
         VALUES (?1,'r','r','chat',?2,?3)",
        rusqlite::params![id, payload, answered],
    )
    .unwrap();
}

fn count(db: &Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

const REF: &str = "INSERT INTO user_question_refs(first_question_id,position,kind,target,origin) \
    VALUES (?1,?2,'run','{\"run_id\":\"r\"}','lead')";
const SUPERSEDE: &str = "INSERT INTO user_question_supersessions(old_first_question_id,\
    new_first_question_id,thread_id,replaced_created_at_ns,superseded_at_ns) \
    VALUES (?1,?2,'t',1,2)";

// Given: a v127 database
// When: v128 is applied and undone
// Then: only the two tables and the thread index appear and disappear
#[test]
fn the_question_ref_tables_are_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 127).unwrap();
    let before = objects(&db);

    apply_up_to(&db, 128).unwrap();
    let (added, kept): (Vec<_>, Vec<_>) = objects(&db)
        .into_iter()
        .partition(|(_, _, table, _)| TABLES.contains(&table.as_str()));
    assert_eq!(kept, before);
    let tables: Vec<_> = added
        .iter()
        .filter(|(kind, ..)| kind == "table")
        .map(|(_, name, ..)| name.as_str())
        .collect();
    assert_eq!(tables, TABLES);
    assert!(
        added
            .iter()
            .any(|(_, name, ..)| name == "user_question_supersessions_thread")
    );

    db.execute_batch(include_str!("../../undo/undo_v128.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
}

// Given: questions with refs and a replacement
// When: the question rows are deleted, and keys are reused
// Then: both tables follow their questions, a position and a replaced group are each unique,
// and a replacement cannot name a group that is not stored yet
#[test]
fn the_rows_follow_their_questions_and_keep_their_keys() {
    let db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    apply_up_to(&db, 128).unwrap();
    question(&db, "old", false);
    assert!(
        db.execute(SUPERSEDE, ["old", "new"]).is_err(),
        "the new question comes first"
    );
    question(&db, "new", false);
    question(&db, "other", false);
    db.execute(SUPERSEDE, ["old", "new"]).unwrap();
    assert!(db.execute(SUPERSEDE, ["old", "other"]).is_err());
    assert!(db.execute(SUPERSEDE, ["other", "new"]).is_err());
    db.execute(REF, rusqlite::params!["new", 0]).unwrap();
    assert!(db.execute(REF, rusqlite::params!["new", 0]).is_err());
    assert!(db.execute(REF, rusqlite::params!["new", -1]).is_err());

    db.execute("DELETE FROM user_questions WHERE id='new'", [])
        .unwrap();
    for table in TABLES {
        assert_eq!(count(&db, table), 0, "{table}");
    }
}

// Given: a pending and an answered question
// When: each is cancelled the way a replacement cancels it
// Then: the pending one closes, the answered one is refused
#[test]
fn only_a_pending_question_can_be_closed() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 128).unwrap();
    question(&db, "pending", false);
    question(&db, "answered", true);
    let close = "UPDATE user_questions SET cancelled=1, \
        payload=json_set(payload,'$.cancelled',json('true')) WHERE id=?1";
    assert_eq!(db.execute(close, ["pending"]).unwrap(), 1);
    assert!(db.execute(close, ["answered"]).is_err());
}
