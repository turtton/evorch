use super::apply_up_to;
use rusqlite::Connection;

fn column(db: &Connection) -> Option<(String, bool)> {
    db.prepare("SELECT name, \"notnull\" FROM pragma_table_info('lanes') WHERE name = 'detached_from_policy'")
        .unwrap()
        .query_row([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))
        .ok()
}

// Given: a v119 database whose lanes have no remembered pre-detach policy
// When: v120 is applied and undone
// Then: the nullable column exists after v120 and is gone after the undo
#[test]
fn the_pre_detach_policy_column_is_nullable_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 119).unwrap();
    assert_eq!(column(&db), None);
    apply_up_to(&db, 120).unwrap();
    assert_eq!(
        column(&db),
        Some(("detached_from_policy".to_owned(), false))
    );
    db.execute_batch(include_str!("../../undo/undo_v120.sql"))
        .unwrap();
    assert_eq!(column(&db), None);
}
