use rusqlite::{Connection, types::Value};

use super::*;
use crate::cloud_ledger::EnvironmentsUnknown;
use crate::repo::cloud_ledger::state::scanning_all::{
    incarnation_state_scanning_all, thread_incarnations_scanning_all,
};
use crate::repo::cloud_ledger::state::{incarnation_state, thread_incarnations};
use crate::{Storage, StorageConfig};

const INDEXES: [&str; 3] = [
    "cloud_destroy_ops_env",
    "cloud_destroy_ops_thread",
    "cloud_destroy_ops_unattributed",
];
const TABLES: [&str; 5] = [
    "cloud_restores",
    "cloud_environments",
    "cloud_incarnations",
    "cloud_destroy_ops",
    "cloud_destroy_outcomes",
];

/// The schema version of the migration, from its place in the list.
fn version() -> u32 {
    let sql = include_str!("v136.sql");
    let index = MIGRATIONS
        .iter()
        .position(|migration| *migration == sql)
        .unwrap();
    u32::try_from(index + 1).unwrap()
}

fn objects(db: &Connection) -> Vec<(String, String, String, Option<String>)> {
    db.prepare("SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn ledger(db: &Connection) -> Vec<Vec<Vec<Value>>> {
    TABLES
        .map(|table| {
            let mut statement = db.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns = statement.column_count();
            statement
                .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        })
        .to_vec()
}

/// A ledger of five lanes with destroys of every origin, outcomes and broken rows.
fn fill(db: &Connection) {
    db.execute_batch(
        "INSERT INTO cloud_restores(epoch,at_ns) VALUES (1,10);
         WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<5)
         INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns)
         SELECT 'thread-'||i,'lane-'||i,'fly','/work/project',1 FROM seq;
         WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<5)
         INSERT INTO cloud_incarnations SELECT 'thread-'||i,1,'fly','env-'||i,1,100 FROM seq;
         INSERT INTO cloud_incarnations VALUES ('thread-1',2,'fly','env-1b',1,100);
         UPDATE cloud_environments SET destroy_requested_at_ns=20,
           destroy_reason='lane_closed', destroy_close_id='close' WHERE thread_id='thread-3';
         INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,
           origin,surface,client_id,epoch,recorded_at_ns,host_cause)
         VALUES
           (1,'lane','fly','env-1','thread-1',1,'human','cli','c',1,1,NULL),
           (2,'lane','fly','env-3','thread-3',1,'lane_close',NULL,NULL,1,1,NULL),
           (3,'lane','fly','env-4','thread-4',1,'lane_close',NULL,NULL,1,1,'idle'),
           (4,'orphan','fly','free',NULL,NULL,'human','cli','c',1,1,NULL);
         INSERT INTO cloud_destroy_outcomes VALUES (1,'confirmed',2), (2,'not_confirmed',2);",
    )
    .unwrap();
    // Rows no build writes: no readable name, an unknown provider and a blob thread ID.
    let admissions: Vec<String> = db
        .prepare(
            "SELECT sql FROM sqlite_master WHERE type='trigger' \
             AND name IN ('cloud_destroy_ops_admit','cloud_incarnations_admit')",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    db.execute_batch(
        "DROP TRIGGER cloud_destroy_ops_admit;
         DROP TRIGGER cloud_incarnations_admit;
         PRAGMA ignore_check_constraints=ON;
         INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,
           origin,surface,client_id,epoch,recorded_at_ns)
         VALUES
           (101,'lane','fly',X'00','thread-5',1,'human','cli','c',1,1),
           (102,'lane','future','env-2','thread-2',1,'human','cli','c',1,1),
           (103,'lane','fly',X'00',X'00',1,'human','cli','c',1,1);
         INSERT INTO cloud_incarnations VALUES (X'00',1,'fly','lost',1,1);
         PRAGMA ignore_check_constraints=OFF;",
    )
    .unwrap();
    for definition in admissions {
        db.execute_batch(&definition).unwrap();
    }
}

// T7
// Given: a ledger written before the indexes existed
// When: they are added and then undone
// Then: no row changes, both readers answer as reading every row did, and the undo restores
//       the earlier schema
#[test]
fn an_existing_ledger_reads_the_same_after_the_indexes_are_added() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("ledger.db"),
        ..Default::default()
    };
    let db = Connection::open(&config.db_path).unwrap();
    apply_up_to(&db, version() - 1).unwrap();
    fill(&db);
    let threads = [1, 2, 3, 4, 5].map(|lane| format!("thread-{lane}"));
    let expected = threads
        .clone()
        .map(|thread_id| thread_incarnations_scanning_all(&db, &thread_id).unwrap());
    let states = || {
        [1, 2].map(|incarnation| {
            threads.clone().map(|thread_id| {
                incarnation_state_scanning_all(&db, &thread_id, incarnation).unwrap()
            })
        })
    };
    let expected_states = states();
    // The broken rows and the outcomes make the answers differ between lanes.
    assert!(expected.iter().all(|listing| listing.unattributed_rows));
    assert!(expected_states[0].windows(2).any(|pair| pair[0] != pair[1]));
    let (schema, rows) = (objects(&db), ledger(&db));

    apply_up_to(&db, version()).unwrap();
    assert_eq!(ledger(&db), rows);
    let added: Vec<_> = objects(&db)
        .into_iter()
        .filter(|object| !schema.contains(object))
        .map(|(kind, name, table, _)| (kind, name, table))
        .collect();
    assert_eq!(
        added,
        INDEXES.map(|name| (
            "index".to_owned(),
            name.to_owned(),
            "cloud_destroy_ops".to_owned()
        ))
    );
    for (thread_id, expected) in threads.iter().zip(&expected) {
        assert_eq!(&thread_incarnations(&db, thread_id).unwrap(), expected);
    }
    for (incarnation, expected) in [1, 2].into_iter().zip(expected_states) {
        for (thread_id, expected) in threads.iter().zip(expected) {
            assert_eq!(
                incarnation_state(&db, thread_id, incarnation).unwrap(),
                expected,
                "{thread_id} {incarnation}"
            );
        }
    }

    db.execute_batch(include_str!("../../undo/undo_v136.sql"))
        .unwrap();
    assert_eq!(objects(&db), schema);
    db.pragma_update(None, "user_version", version() - 1)
        .unwrap();

    let storage = Storage::open(config).unwrap();
    for (thread_id, expected) in threads.iter().zip(&expected) {
        let read = storage
            .handle()
            .cloud_thread_incarnations(thread_id.clone())
            .unwrap();
        assert_eq!(&read, expected);
        let without_writer = storage
            .handle()
            .read_cloud_thread_incarnations(thread_id)
            .unwrap();
        assert_eq!(without_writer, read);
        // The blob thread ID of the ledger may be any thread's.
        assert_eq!(
            without_writer.recovery_environments(),
            Err(EnvironmentsUnknown::UnattributedRows)
        );
    }
    storage.close();
}
