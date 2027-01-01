use rusqlite::Connection;

use super::*;

const TABLE: &str = "github_intake_inbox";

fn apply_up_to(db: &Connection, last: usize) {
    let applied: usize = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    for (index, sql) in MIGRATIONS.iter().take(last).enumerate().skip(applied) {
        let version = index + 1;
        db.execute_batch(sql)
            .unwrap_or_else(|error| panic!("migration v{version}: {error}"));
        db.pragma_update(None, "user_version", version).unwrap();
    }
}

fn migrated() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 135);
    db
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

// Given: a v134 database
// When: v135 is applied and then undone
// Then: only the inbox with its indexes and trigger was added, and the undo restores the v134
//       objects
#[test]
fn v135_is_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 134);
    let before = objects(&db);

    apply_up_to(&db, 135);
    let (added, kept): (Vec<_>, Vec<_>) = objects(&db)
        .into_iter()
        .partition(|(_, _, table, _)| table == TABLE);
    assert_eq!(kept, before);
    assert!(!added.is_empty());

    db.execute_batch(include_str!("../../undo/undo_v135.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
}

#[derive(Clone, Copy)]
struct Row {
    kind: &'static str,
    candidate: &'static str,
    word: &'static str,
    text: &'static str,
    lead_set: &'static str,
    lead_run: &'static str,
    state: &'static str,
    receipt: &'static str,
}

const STATE: Row = Row {
    kind: "state",
    candidate: "'c'",
    word: "'accepted'",
    text: "NULL",
    lead_set: "NULL",
    lead_run: "'run'",
    state: "pending",
    receipt: "NULL",
};

fn insert(db: &Connection, id: &str, binding: &str, row: Row) -> rusqlite::Result<usize> {
    let Row {
        kind,
        candidate,
        word,
        text,
        lead_set,
        lead_run,
        state,
        receipt,
    } = row;
    db.execute(
        &format!(
            "INSERT INTO {TABLE}(item_id,binding_key,intake_thread,generation,kind,candidate_id,\
             route_revision,word,text,lead_set,lead_run_id,state,receipt_prompt_id,\
             created_at_ns,state_at_ns) VALUES ('{id}','{binding}','t',1,'{kind}',{candidate},1,\
             {word},{text},{lead_set},{lead_run},'{state}',{receipt},1,1)"
        ),
        [],
    )
}

// Given: the v135 schema
// When: a row mixes the columns of two kinds, keeps an instruction after delivery, or names a
//       receipt that is not its own
// Then: it is refused, and an instruction longer than its input limit is accepted
#[test]
fn inbox_rows_hold_the_columns_of_their_kind_only() {
    let db = migrated();
    let instruction = Row {
        kind: "instruction",
        word: "NULL",
        text: "'do it'",
        ..STATE
    };
    let route = Row {
        kind: "route_changed",
        candidate: "NULL",
        word: "NULL",
        lead_set: "1",
        lead_run: "NULL",
        ..STATE
    };
    for row in [
        Row {
            word: "NULL",
            ..STATE
        },
        Row {
            text: "'t'",
            ..STATE
        },
        Row {
            candidate: "NULL",
            ..STATE
        },
        Row {
            lead_set: "0",
            ..STATE
        },
        Row {
            text: "NULL",
            ..instruction
        },
        Row {
            state: "obsolete",
            ..instruction
        },
        Row {
            lead_set: "NULL",
            ..route
        },
        Row {
            candidate: "'c'",
            ..route
        },
        Row {
            state: "delivered",
            ..STATE
        },
        Row {
            state: "delivered",
            receipt: "'github-inbox:other'",
            ..STATE
        },
    ] {
        assert!(insert(&db, "x", "a", row).is_err());
    }
    let long: &'static str = format!("'{}'", "a".repeat(4_125)).leak();
    insert(
        &db,
        "long",
        "a",
        Row {
            text: long,
            ..instruction
        },
    )
    .unwrap();
    insert(&db, "state", "a", STATE).unwrap();
    insert(&db, "route", "a", route).unwrap();
    insert(
        &db,
        "done",
        "a",
        Row {
            word: "'completed'",
            state: "delivered",
            receipt: "'github-inbox:done'",
            ..STATE
        },
    )
    .unwrap();
}

// Given: one state word of a candidate in a binding
// When: it is written again for that binding, and for another binding
// Then: only the other binding's row is accepted
#[test]
fn a_state_word_is_unique_within_its_binding_only() {
    let db = migrated();
    insert(&db, "one", "a", STATE).unwrap();

    assert!(insert(&db, "two", "a", STATE).is_err());
    insert(&db, "three", "b", STATE).unwrap();
}

// Given: a deleted thread
// When: an inbox row of it is written
// Then: the tombstone fence refuses it
#[test]
fn inbox_rows_of_a_deleted_thread_are_refused() {
    let db = migrated();
    db.execute(
        "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('t','f',1)",
        [],
    )
    .unwrap();

    assert!(insert(&db, "one", "a", STATE).is_err());
}
