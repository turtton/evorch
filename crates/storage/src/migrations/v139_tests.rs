use super::{MIGRATIONS, apply_migrations, apply_up_to};
use crate::StorageError;
use crate::cloud_ledger::{
    DestroyOrigin, DestroyRead, DestroyRefusal, DestroyTarget, Epoch, NewCloudDestroy, ProviderTag,
    WaiverProvenance, WaiverSurface,
};
use crate::repo::cloud_ledger::destroy::{ownership, record_destroy};
use rusqlite::Connection;

/// The `user_version` this migration brings a database to.
const VERSION: u32 = 138;
const BEFORE: u32 = VERSION - 1;

/// The names that incarnation rows hold, and whether the row still keeps a person from the
/// name: a readable row, a BLOB thread, a creation time that is text, and a TEXT thread
/// that is not valid UTF-8, which cannot be read although SQL sees TEXT.
const HELD: [(&str, bool); 4] = [
    ("env-readable", true),
    ("env-blob", false),
    ("env-time", false),
    ("env-utf8", true),
];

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

/// Every stored value with its type and bytes, as a TEXT that is not UTF-8 has no `String`.
fn rows(db: &Connection) -> Vec<Vec<String>> {
    [
        "SELECT * FROM cloud_incarnations ORDER BY env_name",
        "SELECT * FROM cloud_destroy_ops ORDER BY op_id",
        "SELECT * FROM cloud_destroy_outcomes ORDER BY op_id",
    ]
    .iter()
    .flat_map(|query| {
        let mut statement = db.prepare(query).unwrap();
        let columns = statement.column_count();
        statement
            .query_map([], |row| {
                (0..columns)
                    .map(|i| row.get_ref(i).map(|value| format!("{value:?}")))
                    .collect::<Result<Vec<String>, _>>()
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    })
    .collect()
}

/// A database before this migration with the incarnation rows of [`HELD`], the destroys of
/// a lane and of an orphan, and an outcome.
fn before_with_rows() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, BEFORE).unwrap();
    db.execute_batch(
        "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns)
         VALUES ('t','l','fly','/work/project',1);
         INSERT INTO cloud_restores VALUES (1,1);
         INSERT INTO cloud_incarnations VALUES ('t',1,'fly','env-readable',1,1);",
    )
    .unwrap();
    let admit: String = db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='cloud_incarnations_admit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    db.execute_batch(
        "DROP TRIGGER cloud_incarnations_admit;
         INSERT INTO cloud_incarnations VALUES
           (x'00',1,'fly','env-blob',1,1),
           ('u',1,'fly','env-time',1,'soon'),
           (CAST(x'ff' AS TEXT),1,'fly','env-utf8',1,1);",
    )
    .unwrap();
    db.execute_batch(&admit).unwrap();
    db.execute_batch(
        "INSERT INTO cloud_destroy_ops VALUES
           (1,'lane','fly','env-readable','t',1,'human','cli','c',1,1,NULL),
           (2,'orphan','fly','orphan-0',NULL,NULL,'human','cli','c',1,1,NULL);
         INSERT INTO cloud_destroy_outcomes VALUES (1,'unknown',1);",
    )
    .unwrap();
    db
}

/// Writes the row of a person's destroy of an orphan as SQL, past the check of
/// [`record_destroy`]. Whether the trigger admitted it.
fn admitted(db: &Connection, op_id: u32, name: &str) -> bool {
    let inserted = db.execute(
        "INSERT INTO cloud_destroy_ops VALUES
           (?1,'orphan','fly',?2,NULL,NULL,'human','cli','c',1,1,NULL)",
        rusqlite::params![op_id, name],
    );
    match inserted {
        Ok(_) => true,
        Err(error) => {
            assert!(
                error.to_string().contains("cloud destroy refused"),
                "{name}: {error}"
            );
            false
        }
    }
}

fn orphan(name: &str) -> NewCloudDestroy {
    NewCloudDestroy {
        target: DestroyTarget::Orphan {
            provider: ProviderTag::Fly,
            env_name: name.into(),
        },
        origin: DestroyOrigin::Human(WaiverProvenance {
            surface: WaiverSurface::Cli,
            client_id: "client".into(),
        }),
        epoch: Epoch(1),
        at_ns: 2,
    }
}

/// How many readable destroys of orphans name `name`.
fn orphan_destroys(db: &Connection, name: &str) -> usize {
    ownership(db)
        .unwrap()
        .destroys
        .iter()
        .filter(|read| {
            matches!(
                read,
                DestroyRead::Readable(record)
                    if record.env_name == name
                        && matches!(record.target, DestroyTarget::Orphan { .. })
                        && matches!(record.origin, DestroyOrigin::Human(_))
            )
        })
        .count()
}

fn undo(db: &Connection) {
    db.execute_batch(include_str!("../../undo/undo_v139.sql"))
        .unwrap();
}

// T-W5, K-9
// Given: a database before v139 with incarnation and destroy rows, some of them broken
// When: v139 is applied and undone
// Then: only the admission trigger of destroys changes, by the one added predicate, and no
// row changes
#[test]
fn v139_replaces_only_the_trigger_and_is_removable() {
    let db = before_with_rows();
    let before = objects(&db);
    let stored = rows(&db);

    apply_up_to(&db, VERSION).unwrap();

    let kept = "WHERE i.provider = NEW.provider AND i.env_name = NEW.env_name))";
    let narrowed = "WHERE i.provider = NEW.provider AND i.env_name = NEW.env_name\n         \
        AND typeof(i.thread_id) = 'text' AND typeof(i.created_at_ns) = 'integer'))";
    let expected: Vec<Object> = before
        .iter()
        .cloned()
        .map(|(kind, name, table, sql)| {
            let sql = if name == "cloud_destroy_ops_admit" {
                let sql = sql.unwrap();
                assert_eq!(sql.matches(kept).count(), 1, "{sql}");
                Some(sql.replace(kept, narrowed))
            } else {
                sql
            };
            (kind, name, table, sql)
        })
        .collect();
    assert_ne!(expected, before);
    assert_eq!(objects(&db), expected);
    assert_eq!(rows(&db), stored);

    undo(&db);
    assert_eq!(objects(&db), before);
    assert_eq!(rows(&db), stored);
}

// T-W5, K-11
// Given: names that incarnation rows hold, readable or not
// When: a person's destroy of each as an orphan is recorded before v139, under it, after it
// is undone and after it is applied again
// Then: under v139 the ledger's check and the trigger refuse the same names, the new rows
// read as a person's destroys of orphans also without v139, and a database of a later
// schema is refused
#[test]
fn v139_admits_a_persons_destroy_of_a_name_only_an_unreadable_row_holds() {
    let db = before_with_rows();
    for (number, (name, _)) in (10..).zip(HELD) {
        assert!(!admitted(&db, number, name), "{name}");
    }

    apply_up_to(&db, VERSION).unwrap();
    for (number, (name, held)) in (20..).zip(HELD) {
        let recorded = record_destroy(&db, &orphan(name)).unwrap();
        match recorded {
            Ok(_) => assert!(!held, "{name}"),
            Err(refusal) => {
                assert!(held, "{name}");
                assert_eq!(refusal, DestroyRefusal::NameInLedger, "{name}");
            }
        }
        assert_eq!(admitted(&db, number, name), !held, "{name}");
    }

    undo(&db);
    for (number, (name, held)) in (30..).zip(HELD) {
        // The one `record_destroy` wrote and the one written as SQL.
        let written = if held { 0 } else { 2 };
        assert_eq!(orphan_destroys(&db, name), written, "{name}");
        assert!(!admitted(&db, number, name), "{name}");
    }

    db.pragma_update(None, "user_version", BEFORE).unwrap();
    apply_up_to(&db, VERSION).unwrap();
    for (number, (name, held)) in (40..).zip(HELD) {
        assert_eq!(admitted(&db, number, name), !held, "{name}");
    }

    let supported = u32::try_from(MIGRATIONS.len()).unwrap();
    db.pragma_update(None, "user_version", supported + 1)
        .unwrap();
    assert!(matches!(
        apply_migrations(&db),
        Err(StorageError::SchemaTooNew { found, supported: known })
            if found == supported + 1 && known == supported
    ));
}
