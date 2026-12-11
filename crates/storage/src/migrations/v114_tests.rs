use super::apply_up_to;
use rusqlite::Connection;

fn journal(
    db: &Connection,
    peer: &str,
    seq: i64,
    lane: &str,
    notice: &str,
    terminal: i64,
) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT INTO federation_journal(peer_id,seq,notice_id,remote_lane_id,local_lane_id,kind,terminal,body_json,body_sha256,created_at_ns) VALUES (?1,?2,?3,?4,'l','ready',?5,'{}','h',1)",
        rusqlite::params![peer, seq, notice, lane, terminal],
    )
}

// Given: a v113 database
// When: v114 is applied
// Then: the cluster has one random instance id and an empty journal, and the journal accepts
//       only the next sequence, never changes or loses a row, and takes nothing after a
//       lane's terminal row
#[test]
fn the_journal_is_append_only_contiguous_and_closed_by_its_terminal_row() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 113).unwrap();
    apply_up_to(&db, 114).unwrap();
    let instance: String = db
        .query_row("SELECT instance_id FROM federation_state", [], |r| r.get(0))
        .unwrap();
    assert_eq!(instance.len(), 32);
    db.execute("INSERT INTO federation_peers VALUES ('p','proxy',1)", [])
        .unwrap();
    journal(&db, "p", 1, "a", "n1", 0).unwrap();
    assert!(journal(&db, "p", 3, "a", "n2", 0).is_err(), "a gap");
    assert!(
        journal(&db, "p", 2, "a", "n1", 0).is_err(),
        "a repeated notice id"
    );
    journal(&db, "p", 2, "b", "n2", 0).unwrap();
    journal(&db, "p", 3, "a", "n3", 1).unwrap();
    assert!(
        journal(&db, "p", 4, "a", "n4", 0).is_err(),
        "after a terminal row"
    );
    journal(&db, "p", 4, "b", "n4", 0).unwrap();
    assert!(
        db.execute("UPDATE federation_journal SET body_json='x'", [])
            .is_err()
    );
    assert!(db.execute("DELETE FROM federation_journal", []).is_err());
    assert!(
        db.execute(
            "INSERT OR REPLACE INTO federation_journal(peer_id,seq,notice_id,remote_lane_id,local_lane_id,kind,terminal,body_json,body_sha256,created_at_ns) VALUES ('p',5,'n3','a','l','ready',0,'{}','h',1)",
            []
        )
        .is_err(),
        "a replace of a known notice cannot drop the terminal row"
    );
    db.execute(
        "INSERT INTO federation_ops VALUES ('p','op','h','{}',1)",
        [],
    )
    .unwrap();
    assert!(db.execute("DELETE FROM federation_ops", []).is_err());
    assert!(
        db.execute(
            "INSERT OR REPLACE INTO federation_ops VALUES ('p','op','h2','{}',2)",
            []
        )
        .is_err()
    );
}
