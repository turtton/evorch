use super::apply_up_to;
use rusqlite::Connection;

#[test]
fn cold_release_invalidates_a_stale_reservation_left_by_the_previous_schema() {
    for (revision, expected_state) in [
        (4, ("adopted", "retry_pending")),
        (5, ("invalidated", "quarantined")),
    ] {
        let db = Connection::open_in_memory().unwrap();
        apply_up_to(&db, 88).unwrap();
        db.execute_batch(
            "INSERT INTO restart_transactions
              (restart_id,capture_id,revision,phase,metadata_json,old_builtin_tool_names_json,purpose)
              VALUES('cold','capture',0,'adopted','{}','[]','clean_stop');
             INSERT INTO recovery_manifests VALUES('graph',2,1,0,1,0,'[]');
             INSERT INTO restart_components(restart_id,manifest_id,disposition)
              VALUES('cold','graph','retry_pending'),('cold','sibling','retry_pending');
             INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('claim','graph','prepared');
             INSERT INTO recovery_claim_members VALUES('claim','run','old',4,'new');",
        ).unwrap();
        db.execute("INSERT INTO resume_intents(run_id,incarnation,payload,revision) VALUES('run','old','{}',?1)", [revision]).unwrap();
        apply_up_to(&db, 89).unwrap();
        db.execute(
            "UPDATE recovery_claims SET state='released' WHERE claim_id='claim'",
            [],
        )
        .unwrap();
        let (phase, disposition): (String,String) = db.query_row(
            "SELECT phase,disposition FROM restart_transactions JOIN restart_components USING(restart_id) WHERE manifest_id='sibling'",
            [], |r| Ok((r.get(0)?,r.get(1)?)),
        ).unwrap();
        assert_eq!((phase.as_str(), disposition.as_str()), expected_state);
    }
}

#[test]
fn cold_invalidations_follow_writer_rollback_and_undo_restores_legacy_trigger() {
    let mut db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 88).unwrap();
    db.execute_batch(
        "INSERT INTO restart_transactions
          (restart_id,capture_id,revision,phase,metadata_json,old_builtin_tool_names_json,purpose)
          VALUES('cold','capture',0,'adopted','{}','[]','clean_stop');
         INSERT INTO recovery_manifests VALUES('graph',2,1,0,1,0,'[]');
         INSERT INTO restart_components(restart_id,manifest_id,disposition)
          VALUES('cold','graph','retry_pending'),('cold','sibling','activated');
         INSERT INTO restart_expected_members
          VALUES('cold','run','run','{\"pending_follow_up_ids\":[\"captured\"]}','graph');
         INSERT INTO host_input_receipts
          (prompt_id, run_id, root_run_id, text, status, accepted_at_ns, status_at_ns)
          VALUES('captured','run','run','input','accepted',0,0),
                ('other','run','run','input','accepted',0,0);",
    )
    .unwrap();
    apply_up_to(&db, 89).unwrap();
    fn state(conn: &Connection) -> (String, u64, String, String) {
        conn.query_row(
            "SELECT t.phase,t.revision,c.disposition,s.disposition
             FROM restart_transactions t
             JOIN restart_components c USING(restart_id)
             JOIN restart_components s USING(restart_id)
             WHERE c.manifest_id='graph' AND s.manifest_id='sibling'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }
    let initial = (
        "adopted".into(),
        0,
        "retry_pending".into(),
        "activated".into(),
    );
    let expired = (
        "invalidated".into(),
        1,
        "quarantined".into(),
        "activated".into(),
    );
    db.execute(
        "UPDATE host_input_receipts SET status='unknown' WHERE prompt_id='other'",
        [],
    )
    .unwrap();
    assert_eq!(state(&db), initial);
    {
        let tx = db.transaction().unwrap();
        tx.execute(
            "UPDATE host_input_receipts SET status='unknown' WHERE prompt_id='captured'",
            [],
        )
        .unwrap();
        assert_eq!(state(&tx), expired);
        tx.rollback().unwrap();
    }
    assert_eq!(state(&db), initial);
    db.execute_batch(include_str!("../../undo/undo_v89.sql"))
        .unwrap();
    db.execute(
        "UPDATE host_input_receipts SET status='unknown' WHERE prompt_id='captured'",
        [],
    )
    .unwrap();
    assert_eq!(state(&db), initial);
    db.execute(
        "UPDATE recovery_manifests SET superseded=1 WHERE manifest_id='graph'",
        [],
    )
    .unwrap();
    assert_eq!(
        state(&db),
        (
            "superseded".into(),
            1,
            "retry_pending".into(),
            "activated".into()
        )
    );
}
