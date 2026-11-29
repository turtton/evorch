use super::apply_up_to;
use rusqlite::Connection;

#[test]
fn seal_header_upgrade_and_undo_preserve_unreadable_legacy_evidence() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 85).unwrap();
    db.execute_batch(
        "INSERT INTO restart_transactions
          (restart_id,capture_id,revision,phase,metadata_json,old_builtin_tool_names_json,format_version)
          VALUES('old','capture',3,'armed','not json','[]',3);",
    ).unwrap();
    apply_up_to(&db, 86).unwrap();
    let record = || {
        db.query_row(
        "SELECT revision,phase,metadata_json,format_version FROM restart_transactions WHERE restart_id='old'",
        [],
        |row| Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, u32>(3)?)),
    ).unwrap()
    };
    assert_eq!(record(), (3, "armed".into(), "not json".into(), 3));
    let authority = db.query_row(
        "SELECT db_identity,seal_digest,seal_revision FROM restart_transactions WHERE restart_id='old'",
        [],
        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<u64>>(2)?)),
    ).unwrap();
    assert_eq!(authority, (None, None, None));
    db.execute_batch(include_str!("../../undo/undo_v86.sql"))
        .unwrap();
    assert_eq!(record(), (3, "armed".into(), "not json".into(), 3));
    db.prepare("SELECT archive_at_ns FROM lane_closes").unwrap();
    assert!(
        db.prepare("SELECT purpose,seal_digest FROM restart_transactions")
            .is_err()
    );
    assert!(
        db.prepare("SELECT * FROM restart_excluded_members")
            .is_err()
    );
}
