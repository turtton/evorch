//! Acceptance tests of the per-thread, indexed reads of the incarnation state (U3b-4b PR-a).

use rusqlite::params_from_iter;

use super::*;
use crate::cloud_ledger::IncarnationRead;
use crate::repo::cloud_environments::binding_for_thread_sql;
use crate::repo::cloud_ledger::destroy::DESTROY_COLUMNS;
use crate::repo::cloud_ledger::state::scanning_all::{
    incarnation_state_scanning_all, thread_incarnations_scanning_all,
};
use crate::repo::cloud_ledger::state::{
    UNATTRIBUTED_INCARNATIONS, UNATTRIBUTED_NAMELESS, listing_sql, naming_sql, outcome_sql,
    thread_destroys_sql, thread_incarnations_with_cost, unattributed_destroys_sql,
};

/// A thread ID that is text and cannot be shown.
const UNSHOWABLE: &str = "thread-9\u{7}";

fn state_at(db: &Database, thread_id: &str, incarnation: u32) -> State {
    incarnation_state(&db.conn, thread_id, incarnation).unwrap()
}

fn listed(db: &Database, thread_id: &str) -> ThreadCloudIncarnations {
    thread_incarnations(&db.conn, thread_id).unwrap()
}

fn states(listing: &ThreadCloudIncarnations) -> Vec<State> {
    listing
        .incarnations
        .iter()
        .map(|entry| entry.state)
        .collect()
}

fn scanned(db: &Database, thread_id: &str) -> ThreadCloudIncarnations {
    thread_incarnations_scanning_all(&db.conn, thread_id).unwrap()
}

fn through_writer(f: &Fixture, thread_id: &str) -> ThreadCloudIncarnations {
    let storage = Storage::open(f.config.clone()).unwrap();
    let listing = storage
        .handle()
        .cloud_thread_incarnations(thread_id.into())
        .unwrap();
    storage.close();
    listing
}

fn without_writer(f: &Fixture, thread_id: &str) -> ThreadCloudIncarnations {
    let storage = Storage::open(f.config.clone()).unwrap();
    let listing = storage
        .handle()
        .read_cloud_thread_incarnations(thread_id)
        .unwrap();
    storage.close();
    listing
}

/// A later incarnation, which no build can record yet. `name` is an SQL expression.
fn add_incarnation(db: &Database, lane: u32, incarnation: u32, name: &str) {
    let at = epoch(db).0;
    db.conn
        .execute_batch(&format!(
            "INSERT INTO cloud_incarnations VALUES \
             ('thread-{lane}',{incarnation},'fly',{name},{at},100)"
        ))
        .unwrap();
}

/// `count` destroys in one statement, with the admission checks on. `columns` are the SQL
/// expressions from `op_id` to `client_id`, which may use the row number `i`.
fn many_destroys(db: &Database, count: u32, columns: &str) {
    let at = epoch(db).0;
    db.conn
        .execute_batch(&format!(
            "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<{count}) \
             INSERT INTO cloud_destroy_ops({DESTROY_INSERT_COLUMNS}) \
             SELECT {columns},{at},1 FROM seq"
        ))
        .unwrap();
}

// T5
const ASKED: [(u32, u32); 7] = [(1, 1), (1, 2), (1, 3), (2, 1), (3, 1), (4, 1), (5, 1)];

fn expect_stage(db: &Database, stage: &str, expected: [State; 7]) {
    for lane in [1, 2, 3, 4, 5, 9] {
        let thread_id = thread(lane);
        assert_eq!(
            listed(db, &thread_id),
            scanned(db, &thread_id),
            "{stage}: {thread_id}"
        );
        for incarnation in 1..=3 {
            assert_eq!(
                state_at(db, &thread_id, incarnation),
                incarnation_state_scanning_all(&db.conn, &thread_id, incarnation).unwrap(),
                "{stage}: {thread_id} {incarnation}"
            );
        }
    }
    let one = ASKED.map(|(lane, incarnation)| state_at(db, &thread(lane), incarnation));
    assert_eq!(one, expected, "{stage}");
    let all: Vec<_> = (1..=5)
        .flat_map(|lane| states(&listed(db, &thread(lane))))
        .collect();
    assert_eq!(all, expected, "{stage}: listing");
}

// Given: five lanes, the first with three incarnations
// When: destroy rows that only one of the per-thread reads can find are added stage by stage
// Then: every answer is the one of the derivation that reads every row
#[test]
fn each_read_finds_what_reading_every_row_finds() {
    use State::{DestroyConfirmed as Confirmed, DestroyRecorded as Recorded, Live, Unknown};
    let (_f, db) = ready(5);
    add_incarnation(&db, 1, 2, "'env-1b'");
    add_incarnation(&db, 1, 3, "'env-1c'");
    let at = epoch(&db).0;
    expect_stage(&db, "healthy", [Live; 7]);

    // Found by the environment only.
    plant_destroy(
        &db,
        &format!("101,'orphan','fly','env-1b',NULL,NULL,'human','cli','',{at},1"),
    );
    expect_stage(
        &db,
        "naming",
        [Live, Recorded, Live, Live, Live, Live, Live],
    );

    // Found by the thread only: the provider cannot be read.
    plant_destroy(
        &db,
        &format!("102,'lane','future','zzz','thread-2',1,'human','cli','c',{at},1"),
    );
    expect_stage(
        &db,
        "thread, provider",
        [Live, Recorded, Live, Unknown, Live, Live, Live],
    );

    // Found by the thread only: the name cannot be read.
    plant_destroy(
        &db,
        &format!("103,'lane','fly',X'00','thread-3',1,'human','cli','c',{at},1"),
    );
    expect_stage(
        &db,
        "thread, name",
        [Live, Recorded, Live, Unknown, Unknown, Live, Live],
    );

    // Outcomes: a `confirmed` whose time cannot be read confirms nothing.
    let four = destroy(&db, lane_target(4), by_human()).unwrap();
    plant(
        &db.conn,
        "cloud_destroy_outcomes",
        &format!(
            "INSERT INTO cloud_destroy_outcomes VALUES ({},'confirmed','bad')",
            four.op_id
        ),
    );
    let one = destroy(&db, lane_target(1), by_human()).unwrap();
    answer(&db, one.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    expect_stage(
        &db,
        "outcomes",
        [Confirmed, Recorded, Live, Unknown, Unknown, Recorded, Live],
    );

    // Rows of another thread.
    plant_destroy(
        &db,
        &format!("104,'lane','fly',X'00','thread-9',1,'human','cli','c',{at},1"),
    );
    plant_destroy(
        &db,
        &format!("105,'lane','future','zzz','thread-9',1,'human','cli','c',{at},1"),
    );
    expect_stage(
        &db,
        "unrelated",
        [Confirmed, Recorded, Live, Unknown, Unknown, Recorded, Live],
    );

    // Last, as it would hide a missed row: neither a name nor a thread.
    plant_destroy(
        &db,
        &format!("106,'orphan','fly',X'00',NULL,NULL,'human','cli','c',{at},1"),
    );
    expect_stage(
        &db,
        "unattributed",
        [
            Confirmed, Recorded, Unknown, Unknown, Unknown, Recorded, Unknown,
        ],
    );
}

// T6a
fn plan(conn: &Connection, sql: &str, values: &[Value]) -> Vec<String> {
    conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(params_from_iter(values), |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// A node of a plan that reads no table.
fn reads_no_table(node: &str) -> bool {
    node == "SCAN CONSTANT ROW"
        || node
            .strip_prefix("SCALAR SUBQUERY ")
            .is_some_and(|number| number.parse::<u32>().is_ok())
}

/// Every statement of the derivation reads its table only as `expected` says.
fn assert_indexed_plans(conn: &Connection, data: &str) {
    let text = |value: &str| Value::Text(value.into());
    let one = || Value::Integer(1);
    let statements = [
        (
            binding_for_thread_sql(),
            vec![text("thread-1")],
            "SEARCH cloud_environments USING PRIMARY KEY (thread_id=?)",
        ),
        (
            listing_sql(),
            vec![text("thread-1")],
            "SEARCH cloud_incarnations USING PRIMARY KEY (thread_id=?)",
        ),
        (
            incarnation_row_sql(),
            vec![text("thread-1"), one()],
            "SEARCH cloud_incarnations USING PRIMARY KEY (thread_id=? AND incarnation=?)",
        ),
        (
            naming_sql(),
            vec![text("fly"), text("env-1")],
            "SEARCH cloud_destroy_ops USING INDEX cloud_destroy_ops_env \
             (provider=? AND env_name=?)",
        ),
        (
            thread_destroys_sql(),
            vec![text("thread-1")],
            "SEARCH cloud_destroy_ops USING INDEX cloud_destroy_ops_thread (thread_id=?)",
        ),
        (
            unattributed_destroys_sql(),
            vec![],
            "SCAN cloud_destroy_ops USING INDEX cloud_destroy_ops_unattributed",
        ),
        (
            outcome_sql(),
            vec![one()],
            "SEARCH cloud_destroy_outcomes USING PRIMARY KEY (op_id=?)",
        ),
        (
            UNATTRIBUTED_INCARNATIONS.to_owned(),
            vec![],
            "SEARCH cloud_incarnations USING PRIMARY KEY (thread_id>?)",
        ),
    ];
    for (sql, values, expected) in statements {
        let nodes = plan(conn, &sql, &values);
        let (tables, others): (Vec<_>, Vec<_>) = nodes
            .iter()
            .partition(|node| node.starts_with("SCAN cloud_") || node.starts_with("SEARCH cloud_"));
        assert_eq!(tables, [expected], "{data}: {sql}");
        assert!(
            others.iter().all(|node| reads_no_table(node)),
            "{data}: {sql}: {others:?}"
        );
    }
}

// Given: a healthy ledger, one with 3,000 destroys of one thread and environment, and one with
// 3,000 destroys that name neither an environment nor a thread
// When: each statement of the derivation is explained before and after `ANALYZE`
// Then: each uses the expected index
#[test]
fn every_read_stays_indexed_on_skewed_ledgers() {
    let (_healthy_files, healthy) = ready(2);
    let record = destroy(&healthy, lane_target(1), by_human()).unwrap();
    answer(&healthy, record.op_id, DestroyOutcomeTag::Confirmed).unwrap();

    let (_one_thread_files, one_thread) = ready(1);
    many_destroys(
        &one_thread,
        3000,
        "i,'lane','fly','env-1','thread-1',1,'human','cli','c'",
    );

    let (_unattributed_files, unattributed) = ready(1);
    many_destroys(
        &unattributed,
        3000,
        "i,'orphan','fly','env-u'||char(0),NULL,NULL,'human','cli','c'",
    );
    destroy(&unattributed, lane_target(1), by_human()).unwrap();

    for (data, db) in [
        ("healthy", &healthy),
        ("one thread", &one_thread),
        ("unattributed", &unattributed),
    ] {
        assert_indexed_plans(&db.conn, data);
        db.conn.execute_batch("ANALYZE").unwrap();
        assert_indexed_plans(&db.conn, &format!("{data}, analyzed"));
    }
}

// T6b
// Given: the migrated schema
// When: the definition of the partial index is read
// Then: its condition is the one the query asks for
#[test]
fn the_partial_index_covers_exactly_the_queried_condition() {
    let (_f, db) = ready(0);
    let definition: String = db
        .conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='cloud_destroy_ops_unattributed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let normalized = |sql: &str| sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let (_, condition) = definition.split_once("WHERE").unwrap();
    assert_eq!(normalized(condition), normalized(UNATTRIBUTED_NAMELESS));
}

// T8
// Given: a destroy of no thread for every kind of stored name
// When: the partial index is asked which have no readable name, before and after `ANALYZE`
// Then: they are the ones the row decoder reads no name from
#[test]
fn the_index_condition_agrees_with_the_decoder_on_every_name() {
    let (_f, db) = ready(0);
    let at = epoch(&db).0;
    let longest = format!("'{}'", "a".repeat(63));
    let too_long = format!("'{}'", "a".repeat(64));
    let names = [
        "'env-1'",
        "'a'",
        &longest,
        &too_long,
        "''",
        "'-a'",
        "'1a'",
        "'Aa'",
        "'a_b'",
        "'a b'",
        "'é'",
        "'a'||char(0)",
        "char(0)||'a'",
        "'ab'||char(0)||'c'",
        "CAST(x'61c361' AS TEXT)",
        "CAST(x'6180' AS TEXT)",
        "CAST(x'61ff62' AS TEXT)",
        "CAST(x'c3' AS TEXT)",
        "X'61'",
        "12",
        "1.5",
    ];
    for (op_id, name) in (1..).zip(names) {
        plant_destroy(
            &db,
            &format!("{op_id},'orphan','fly',{name},NULL,NULL,'human','cli','c',{at},1"),
        );
    }
    let nameless = |read: DestroyRead| match read {
        DestroyRead::Readable(_) => None,
        DestroyRead::Unreadable {
            op_id, env_name, ..
        } => env_name.is_none().then(|| op_id.unwrap()),
    };
    let decoded: BTreeSet<u64> = rows(
        &db.conn,
        &format!("SELECT {DESTROY_COLUMNS} FROM cloud_destroy_ops"),
        [],
        read_destroy,
    )
    .unwrap()
    .into_iter()
    .filter_map(nameless)
    .collect();
    // All but 'env-1', 'a' and the 63 byte name.
    assert_eq!(decoded, (4..=21).collect());

    let indexed = || -> BTreeSet<u64> {
        rows(
            &db.conn,
            &format!(
                "SELECT op_id FROM cloud_destroy_ops \
                 INDEXED BY cloud_destroy_ops_unattributed WHERE {UNATTRIBUTED_NAMELESS}"
            ),
            [],
            |row| row.get(0),
        )
        .unwrap()
        .into_iter()
        .collect()
    };
    assert_eq!(indexed(), decoded);
    db.conn.execute_batch("ANALYZE").unwrap();
    assert_eq!(indexed(), decoded, "analyzed");

    // The column is NOT NULL, so NULL is asked of a row made up by the query.
    let (holds, read): (bool, DestroyRead) = db
        .conn
        .query_row(
            &format!(
                "WITH v({DESTROY_COLUMNS}) AS (VALUES \
                 (1,'orphan','fly',NULL,NULL,NULL,'human','cli','c',1,1,NULL)) \
                 SELECT {DESTROY_COLUMNS}, ({UNATTRIBUTED_NAMELESS}) FROM v"
            ),
            [],
            |row| Ok((row.get(12)?, read_destroy(row)?)),
        )
        .unwrap();
    assert!(holds);
    assert_eq!(nameless(read), Some(1));
}

// T9 (a) and (b)
// Given: an incarnation row whose thread ID is the text of lane 1 followed by a control
// character
// When: lane 1 is read
// Then: the row is neither its incarnation nor unattributed, unlike a blob thread ID, and
// the ID is still not shown
#[test]
fn an_unshowable_text_thread_id_of_an_incarnation_is_of_no_other_thread() {
    let (f, db) = ready(1);
    let before = listed(&db, &thread(1));
    assert!(!before.unattributed_rows);
    let at = epoch(&db).0;
    plant(
        &db.conn,
        "cloud_incarnations",
        &format!(
            "INSERT INTO cloud_incarnations VALUES ('thread-1'||char(7),1,'fly','env-x',{at},1)"
        ),
    );
    assert_eq!(listed(&db, &thread(1)), before);
    assert_eq!(through_writer(&f, &thread(1)), before);
    assert_eq!(without_writer(&f, &thread(1)), before);
    assert!(before.recovery_environments().is_ok());
    assert_eq!(state_at(&db, &thread(1), 1), State::Live);
    // The intended difference from reading every row.
    assert_eq!(
        scanned(&db, &thread(1)),
        ThreadCloudIncarnations {
            unattributed_rows: true,
            ..before
        }
    );

    corrupt(
        &db.conn,
        "cloud_incarnations",
        "UPDATE cloud_incarnations SET created_at_ns='bad' WHERE env_name='env-x'",
    );
    let unreadable: Vec<_> = restore(&db, 20)
        .ledger
        .incarnations
        .into_iter()
        .filter(|read| matches!(read, IncarnationRead::Unreadable { .. }))
        .collect();
    assert_eq!(
        unreadable,
        [IncarnationRead::Unreadable { thread_id: None }]
    );

    plant(
        &db.conn,
        "cloud_incarnations",
        &format!("INSERT INTO cloud_incarnations VALUES (X'00',1,'fly','lost',{at},1)"),
    );
    for listing in [
        listed(&db, &thread(1)),
        through_writer(&f, &thread(1)),
        scanned(&db, &thread(1)),
    ] {
        assert!(listing.unattributed_rows);
    }
    assert_eq!(
        without_writer(&f, &thread(1)),
        through_writer(&f, &thread(1))
    );
}

// T9, L6 (1)
// Given: a lane whose thread ID cannot be shown, and five other lanes
// When: a destroy without a readable name carries that thread ID
// Then: only that lane becomes unknown, and the ID is still not shown
#[test]
fn a_nameless_destroy_of_an_unshowable_thread_id_is_of_that_thread_only() {
    let (f, db) = ready(5);
    crate::repo::cloud_ledger::bind_for_test(
        &db.conn,
        UNSHOWABLE,
        "lane-9",
        ProviderTag::Fly,
        PROJECT,
        1,
    )
    .unwrap();
    record_first_incarnation(&db.conn, UNSHOWABLE, "env-9", epoch(&db), 100)
        .unwrap()
        .unwrap();
    assert_eq!(state_at(&db, UNSHOWABLE, 1), State::Live);
    assert_eq!(states(&listed(&db, UNSHOWABLE)), [State::Live]);
    let others: Vec<_> = (1..=5).map(|lane| listed(&db, &thread(lane))).collect();

    let at = epoch(&db).0;
    plant_destroy(
        &db,
        &format!("101,'lane','fly',X'00','thread-9'||char(7),1,'human','cli','c',{at},1"),
    );

    assert_eq!(state_at(&db, UNSHOWABLE, 1), State::Unknown);
    assert_eq!(states(&listed(&db, UNSHOWABLE)), [State::Unknown]);
    assert_eq!(through_writer(&f, UNSHOWABLE), listed(&db, UNSHOWABLE));
    assert_eq!(without_writer(&f, UNSHOWABLE), listed(&db, UNSHOWABLE));
    for (lane, before) in (1..).zip(&others) {
        assert_eq!(&listed(&db, &thread(lane)), before);
        assert_eq!(&through_writer(&f, &thread(lane)), before);
        assert_eq!(&without_writer(&f, &thread(lane)), before);
        assert_eq!(state_at(&db, &thread(lane), 1), State::Live);
        // The intended difference from reading every row.
        assert_eq!(states(&scanned(&db, &thread(lane))), [State::Unknown]);
    }

    corrupt(
        &db.conn,
        "cloud_destroy_ops",
        "UPDATE cloud_destroy_ops SET recorded_at_ns='bad'",
    );
    assert_eq!(
        owned(&db).destroys,
        [DestroyRead::Unreadable {
            op_id: Some(101),
            thread_id: None,
            provider: Some(ProviderTag::Fly),
            env_name: None,
        }]
    );
}

// T9, invalid UTF-8
// Given: two lanes, and rows whose thread ID is text that is not valid UTF-8
// When: an incarnation row and then a destroy without a readable name carry such an ID
// Then: they are of no thread, unlike NULL or a blob: nothing is unattributed and the lanes
// stay live
#[test]
fn a_text_thread_id_that_is_not_utf8_is_of_no_thread() {
    const NOT_UTF8: &str = "CAST(x'ff' AS TEXT)";
    let (f, db) = ready(2);
    let before = [listed(&db, &thread(1)), listed(&db, &thread(2))];
    let at = epoch(&db).0;

    plant(
        &db.conn,
        "cloud_incarnations",
        &format!("INSERT INTO cloud_incarnations VALUES ({NOT_UTF8},1,'fly','env-x',{at},1)"),
    );
    for (lane, before) in (1..).zip(&before) {
        assert!(!before.unattributed_rows);
        assert_eq!(&listed(&db, &thread(lane)), before);
        assert_eq!(&through_writer(&f, &thread(lane)), before);
        // The intended difference from reading every row.
        assert!(scanned(&db, &thread(lane)).unattributed_rows);
    }

    plant_destroy(
        &db,
        &format!("101,'lane','fly',X'00',{NOT_UTF8},1,'human','cli','c',{at},1"),
    );
    for (lane, before) in (1..).zip(&before) {
        assert_eq!(state_at(&db, &thread(lane), 1), State::Live);
        assert_eq!(&listed(&db, &thread(lane)), before);
        assert_eq!(&through_writer(&f, &thread(lane)), before);
        // The intended difference from reading every row.
        assert_eq!(states(&scanned(&db, &thread(lane))), [State::Unknown]);
    }
}

// Given: a ledger that lacks one of the destroy indexes or the outcome table
// When: a lane is read, with no destroy whose outcome would be asked for
// Then: the read is an error, not an answer
#[test]
fn a_missing_index_or_outcome_table_is_an_error() {
    for broken in [
        "DROP INDEX cloud_destroy_ops_env",
        "DROP INDEX cloud_destroy_ops_thread",
        "DROP INDEX cloud_destroy_ops_unattributed",
        "DROP TABLE cloud_destroy_outcomes",
    ] {
        let (_f, db) = ready(1);
        assert_eq!(state_at(&db, &thread(1), 1), State::Live);
        db.conn.execute_batch(broken).unwrap();
        assert!(
            thread_incarnations(&db.conn, &thread(1)).is_err(),
            "{broken}: listing"
        );
        assert!(
            incarnation_state(&db.conn, &thread(1), 1).is_err(),
            "{broken}: one"
        );
    }
}

// T9, L6 (2)
// Given: lanes with a recorded destroy, a confirmed one and none
// When: a destroy without a readable name has a blob as its thread ID
// Then: as with no thread ID, only the lane without evidence of its own becomes unknown
#[test]
fn a_nameless_destroy_of_a_blob_thread_id_may_be_of_any_thread() {
    let (f, db) = ready(3);
    let recorded = destroy(&db, lane_target(1), by_human()).unwrap();
    let confirmed = destroy(&db, lane_target(2), by_human()).unwrap();
    answer(&db, confirmed.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    assert_eq!(state(&db, 3), State::Live);

    plant_destroy(
        &db,
        &format!(
            "101,'lane','fly',X'00',X'00',1,'human','cli','c',{},1",
            recorded.epoch.0
        ),
    );
    for (lane, expected) in [
        (1, State::DestroyRecorded),
        (2, State::DestroyConfirmed),
        (3, State::Unknown),
    ] {
        assert_eq!(state(&db, lane), expected, "lane {lane}");
        assert_eq!(listing(&db, lane), scanned(&db, &thread(lane)));
        assert_eq!(listing(&db, lane), through_writer(&f, &thread(lane)));
        assert_eq!(listing(&db, lane), without_writer(&f, &thread(lane)));
    }
}

// T10
// Given: a lane with three incarnations, two destroys and an outcome
// When: rows that are not of its thread and name none of its environments are added
// Then: the answer, the rows fetched and the statements run stay the same; a destroy of no
// thread and no name changes only the answer
#[test]
fn other_threads_rows_are_not_read() {
    let (_f, db) = ready(1);
    add_incarnation(&db, 1, 2, "'env-1b'");
    add_incarnation(&db, 1, 3, "'env-1c'");
    let one = destroy(&db, lane_target(1), by_human()).unwrap();
    answer(&db, one.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    let second = DestroyTarget::Lane {
        thread_id: thread(1),
        incarnation: 2,
    };
    destroy(&db, second, by_human()).unwrap();
    let cost = || thread_incarnations_with_cost(&db.conn, &thread(1)).unwrap();
    let (answered, fetched) = cost();
    assert_eq!(
        states(&answered),
        [State::DestroyConfirmed, State::DestroyRecorded, State::Live]
    );
    // k = 3 incarnations and c = 2 lane destroys naming them: k + c + 5 statements. Rows:
    // the binding, 3 incarnations, 2 destroys by name, 2 by thread, 1 outcome and the two
    // existence checks.
    assert_eq!((fetched.statements, fetched.rows), (10, 11));

    // A thread whose environment name holds a NUL: its destroys are nameless but its own.
    cloud_lane(&db, 2);
    add_incarnation(&db, 2, 1, "'env-u'||char(0)");
    many_destroys(
        &db,
        1000,
        "i,'lane','fly','env-u'||char(0),'thread-2',1,'human','cli','c'",
    );
    let at = epoch(&db).0;
    let others = "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<300)";
    db.conn
        .execute_batch(&format!(
            "{others} INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,\
             bound_at_ns) SELECT 'other-'||i,'other-lane-'||i,'fly','{PROJECT}',1 FROM seq;
             {others} INSERT INTO cloud_incarnations \
             SELECT 'other-'||i,1,'fly','env-other-'||i,{at},1 FROM seq;
             {others} INSERT INTO cloud_incarnations \
             SELECT 'other-'||i,2,'fly','x'||i||char(0),{at},1 FROM seq;
             {others} INSERT INTO cloud_destroy_ops({DESTROY_INSERT_COLUMNS}) \
             SELECT 10000+i,'lane','fly','env-other-'||i,'other-'||i,1,'human','cli','c',{at},\
             iif(i%2=0,1,'bad') FROM seq;
             {others} INSERT INTO cloud_destroy_ops({DESTROY_INSERT_COLUMNS}) \
             SELECT 20000+i,'lane','fly','x'||i||char(0),'other-'||i,2,'human','cli','c',{at},1 \
             FROM seq;
             {others} INSERT INTO cloud_destroy_ops({DESTROY_INSERT_COLUMNS}) \
             SELECT 30000+i,'orphan','future','env-1',NULL,NULL,'human','cli','c',{at},1 \
             FROM seq WHERE i=1"
        ))
        .unwrap();
    assert_eq!(cost(), (answered.clone(), fetched));

    // Not an unrelated row: it may be of any thread.
    plant_destroy(
        &db,
        &format!("40000,'orphan','fly',X'00',NULL,NULL,'human','cli','c',{at},1"),
    );
    let (unattributed, still) = cost();
    assert_eq!(
        states(&unattributed),
        [
            State::DestroyConfirmed,
            State::DestroyRecorded,
            State::Unknown
        ]
    );
    assert_eq!(still, fetched);
}
