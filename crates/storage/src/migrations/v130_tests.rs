use super::apply_up_to;
use rusqlite::{Connection, params};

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

fn question(db: &Connection, id: &str) {
    db.execute(
        "INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload,answered) \
         VALUES (?1,'r','r','chat','{}',0)",
        [id],
    )
    .unwrap();
}

fn summary(db: &Connection, question: &str, counts: [i64; 4]) -> Result<usize, rusqlite::Error> {
    let [omitted, total, overflow, incomplete] = counts;
    db.execute(
        "INSERT INTO user_question_wake(first_question_id,omitted,total,overflow,incomplete) \
         VALUES (?1,?2,?3,?4,?5)",
        params![question, omitted, total, overflow, incomplete],
    )
}

// Given: a v129 database
// When: v130 is applied and undone
// Then: only the wake count table appears and disappears
#[test]
fn the_wake_count_table_is_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 129).unwrap();
    let before = objects(&db);

    apply_up_to(&db, 130).unwrap();
    let (added, kept): (Vec<_>, Vec<_>) = objects(&db)
        .into_iter()
        .partition(|(_, _, table, _)| table == "user_question_wake");
    assert_eq!(kept, before);
    assert!(added.iter().any(|(kind, ..)| kind == "table"));

    db.execute_batch(include_str!("../../undo/undo_v130.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
}

// Given: a question
// When: counts are stored for it and it is deleted
// Then: one row per stored question holds, impossible counts are refused and the row follows
// its question
#[test]
fn the_counts_follow_their_question_and_are_constrained() {
    let db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    apply_up_to(&db, 130).unwrap();
    assert!(
        summary(&db, "asked", [0, 0, 0, 0]).is_err(),
        "no such question"
    );
    question(&db, "asked");
    for impossible in [[-1, 0, 0, 0], [2, 1, 0, 0], [0, 0, 2, 0], [0, 0, 0, 2]] {
        assert!(summary(&db, "asked", impossible).is_err(), "{impossible:?}");
    }
    summary(&db, "asked", [1, 2, 1, 1]).unwrap();
    assert!(
        summary(&db, "asked", [0, 0, 0, 0]).is_err(),
        "one per group"
    );

    db.execute("DELETE FROM user_questions WHERE id='asked'", [])
        .unwrap();
    let left: i64 = db
        .query_row("SELECT count(*) FROM user_question_wake", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(left, 0);
}
