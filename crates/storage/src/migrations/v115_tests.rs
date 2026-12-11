use super::apply_up_to;
use rusqlite::Connection;

// Given: a v114 database with an outbox row of an existing source
// When: v115 is applied
// Then: the row survives unchanged, a federation row needs its key and no lane, reminder or
//       pull request, and the local side has one random peer id and no binding yet
#[test]
fn the_outbox_gains_a_federation_source_and_keeps_its_rows() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 114).unwrap();
    db.execute(
        "INSERT INTO lane_notifications(notification_id,source_kind,pr_key,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload) VALUES ('n1','pull_request_checks_failed','pr',1,'k','s','t','t','{}')",
        [],
    )
    .unwrap();
    apply_up_to(&db, 115).unwrap();
    let kept: String = db
        .query_row(
            "SELECT destination_thread_id FROM lane_notifications WHERE notification_id='n1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, "t");
    db.execute(
        "INSERT INTO lane_notifications(notification_id,source_kind,federation_key,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload) VALUES ('f1','federation','b:i:n',1,'ready','n','fed','lead','{}')",
        [],
    )
    .unwrap();
    assert!(
        db.execute(
            "INSERT INTO lane_notifications(notification_id,source_kind,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload) VALUES ('f2','federation',1,'ready','n','fed','lead','{}')",
            [],
        )
        .is_err(),
        "a federation row needs its key"
    );
    let peer: String = db
        .query_row("SELECT peer_id FROM federation_link_identity", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(peer.starts_with("peer-") && peer.len() == 37);
    let bindings: i64 = db
        .query_row("SELECT COUNT(*) FROM federation_bindings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bindings, 0);
}
