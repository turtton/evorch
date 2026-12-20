use super::apply_up_to;
use crate::{Database, sidebar_projection::CloseProjection};
use rusqlite::Connection;

/// The close projection as it read at v89/v90: the reason is only `lane_closes.archive_at_ns`.
/// The production query also reads columns that exist from v118, so it cannot run on these versions.
fn close_projection_v90(conn: &Connection, lane: &str) -> Option<CloseProjection> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT l.lane_id,l.thread_id,l.current_close_id,c.archive_at_ns,l.request_revision,l.management_revision
         FROM lanes l LEFT JOIN lane_closes c ON c.close_id=l.current_close_id AND c.lane_id=l.lane_id
         WHERE l.lane_id=?1 AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)",
        [lane],
        |row| {
            Ok(CloseProjection {
                lane_id: row.get(0)?,
                thread_id: row.get(1)?,
                current_close_id: row.get(2)?,
                archive_at_ns: row.get(3)?,
                request_revision: row.get(4)?,
                management_revision: row.get(5)?,
            })
        },
    )
    .optional()
    .unwrap()
}

#[test]
fn only_live_current_closes_without_a_reason_become_pending() {
    let conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    apply_up_to(&conn, 89).unwrap();
    conn.execute_batch(
        "WITH fixtures(id) AS (VALUES ('legacy'), ('reopened'), ('projected'), ('deleted'), ('dead-root'))
         INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,
          scope,lead_thread_id,policy,management_revision,brief_json,brief_revision,request_hash,
          start_seed,root_run_id,generation,created_at_ns,updated_at_ns,last_activity_at_ns)
         SELECT id,id||'-thread','lead','lead-root',id,'lane','lead','attached',1,'{}',1,'fixture',
          'seed',id||'-run',1,1,1,1 FROM fixtures;
         INSERT INTO lane_closes(close_id,lane_id,kind,payload,archive_at_ns)
         VALUES ('current','legacy','lead_closed','{\"at_ns\":1}',NULL),
                ('history','legacy','lead_closed','{}',NULL),
                ('released','reopened','lead_closed','{}',NULL),
                ('explicit','projected','lead_closed','{}',42),
                ('deleted-close','deleted','lead_closed','{}',NULL),
                ('dead-root-close','dead-root','lead_closed','{}',NULL);
         UPDATE lanes SET current_close_id='current' WHERE lane_id='legacy';
         UPDATE lanes SET current_close_id='released' WHERE lane_id='reopened';
         UPDATE lanes SET brief_revision=brief_revision+1 WHERE lane_id='reopened';
         UPDATE lanes SET current_close_id='explicit' WHERE lane_id='projected';
         UPDATE lanes SET close_projection_pending=0 WHERE lane_id='projected';
         UPDATE lanes SET current_close_id='deleted-close' WHERE lane_id='deleted';
         UPDATE lanes SET current_close_id='dead-root-close' WHERE lane_id='dead-root';
         INSERT INTO thread_tombstones VALUES ('deleted-thread','deleted-thread',2);
         INSERT INTO run_tombstones VALUES ('dead-root-run','dead-root-thread','dead-root-thread');",
    )
    .unwrap();
    let db = Database::from_connection(conn);
    let before = close_projection_v90(&db.conn, "legacy").unwrap();
    let reopened = close_projection_v90(&db.conn, "reopened").unwrap();
    let projected = close_projection_v90(&db.conn, "projected").unwrap();
    assert!(before.archive_at_ns.is_none());
    assert!(reopened.current_close_id.is_none());
    assert_eq!(db.pending_close_projection_after(None).unwrap(), None);

    apply_up_to(&db.conn, 90).unwrap();

    let current = close_projection_v90(&db.conn, "legacy").unwrap();
    let at_ns = current.archive_at_ns.expect("backfilled reason");
    assert!(at_ns > 1);
    assert_eq!(
        current,
        CloseProjection {
            archive_at_ns: Some(at_ns),
            ..before
        }
    );
    assert_eq!(
        db.pending_close_projection_after(None).unwrap().as_deref(),
        Some("legacy")
    );
    assert_eq!(
        db.pending_close_projection_after(Some("legacy")).unwrap(),
        None
    );
    assert_eq!(close_projection_v90(&db.conn, "reopened"), Some(reopened));
    assert_eq!(close_projection_v90(&db.conn, "projected"), Some(projected));
    let unchanged: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM lane_closes
             WHERE close_id IN ('history','released','deleted-close','dead-root-close')
               AND payload='{}' AND archive_at_ns IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unchanged, 4);
    assert_eq!(
        db.conn
            .query_row(
                "SELECT payload FROM lane_closes WHERE close_id='current'",
                [],
                |row| { row.get::<_, String>(0) }
            )
            .unwrap(),
        "{\"at_ns\":1}"
    );
    let error = db
        .conn
        .execute(
            "UPDATE lane_closes SET payload='{}' WHERE close_id='current'",
            [],
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("lane close history is immutable")
    );
}
