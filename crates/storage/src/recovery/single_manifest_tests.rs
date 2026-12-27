//! `recovery_manifest(id)` must yield exactly what `recovery_manifests()` yields for
//! that ID, and must not leave its read snapshot open.
use super::*;

/// One healthy manifest and one per way a row can fail to load.
fn database() -> Database {
    let db = Database::open_in_memory().unwrap();
    for (id, schema, members, edge_count) in [
        ("healthy", 2, 1, 0),
        ("unsupported", 1, 1, 0),
        ("missing-edge", 2, 1, 1),
        ("missing-member", 2, 2, 0),
        ("corrupt-member", 2, 1, 0),
    ] {
        db.conn
            .execute(
                "INSERT INTO recovery_manifests VALUES(?1,?2,1,0,?3,?4,'[]')",
                params![id, schema, members, edge_count],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO recovery_members VALUES(?1,?2,'old',0,NULL,1,'{}')",
                params![id, format!("run-{id}")],
            )
            .unwrap();
    }
    db.conn
        .execute(
            "UPDATE recovery_members SET intent_revision='broken' WHERE manifest_id='corrupt-member'",
            [],
        )
        .unwrap();
    db
}

#[test]
fn single_manifest_read_matches_its_listing_entry_and_ends_its_snapshot() {
    let db = database();
    let listed = db.recovery_manifests().unwrap();
    assert_eq!(listed.len(), 5);
    assert_eq!(listed.iter().filter(|load| load.record.is_err()).count(), 4);
    for load in listed {
        let single = db.recovery_manifest(&load.manifest_id).unwrap();
        assert_eq!(single.manifest_id, load.manifest_id);
        assert_eq!(single.record, load.record, "{}", load.manifest_id);
        assert!(db.conn.is_autocommit(), "{}", load.manifest_id);
    }
    let absent = db.recovery_manifest("absent").unwrap();
    assert_eq!(absent.manifest_id, "absent");
    assert_eq!(absent.record, Err(RecoveryProblem::CorruptManifest));
    assert!(db.conn.is_autocommit());
}
