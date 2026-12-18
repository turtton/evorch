//! The lenient reads against real SQLite rows that do not decode.
//!
//! Every damaged value here is a BLOB or malformed text stored where the schema expects
//! text or JSON, the way an older or foreign writer leaves it; no row is changed by a read.

use std::collections::HashSet;

use event_bus::UserQuestion;
use rusqlite::{Connection, params};

use crate::threads::ThreadCursor;
use crate::{Database, StorageError};

const ROOT: &str = "/repo";

fn blob() -> Vec<u8> {
    vec![0xff, 0x00, 0xfe]
}

fn thread(conn: &Connection, id: &str, updated_at_ns: i64, damaged: bool) {
    let title: Box<dyn rusqlite::ToSql> = if damaged {
        Box::new(blob())
    } else {
        Box::new(format!("title {id}"))
    };
    conn.execute(
        "INSERT INTO threads (thread_id, project_root, title, created_at_ns, updated_at_ns, source) \
         VALUES (?1, ?2, ?3, 1, ?4, 'host')",
        params![id, ROOT, title, updated_at_ns],
    )
    .unwrap();
}

/// Reads every page of the project the way the projection does, and the pages' sizes.
fn every_page(database: &Database) -> (Vec<String>, u32, Vec<usize>) {
    let (mut ids, mut skipped, mut sizes) = (Vec::new(), 0, Vec::new());
    let mut cursor: Option<ThreadCursor> = None;
    loop {
        // The sizes bound the loop: a page that repeats itself would never end.
        assert!(sizes.len() < 20, "paging did not end after {sizes:?}");
        let page = database
            .threads_in_project_lenient(ROOT, cursor.as_ref(), 200)
            .unwrap();
        skipped += page.skipped;
        sizes.push(page.value.threads.len());
        ids.extend(page.value.threads.into_iter().map(|t| t.thread_id));
        cursor = page.value.next_cursor;
        if cursor.is_none() {
            return (ids, skipped, sizes);
        }
    }
}

fn threads_with(damaged: impl Fn(usize) -> bool, count: usize) -> (Database, Vec<String>, usize) {
    let database = Database::open_in_memory().unwrap();
    let (mut healthy, mut damaged_count) = (Vec::new(), 0);
    for index in 0..count {
        let id = format!("t{index:04}");
        let bad = damaged(index);
        // Newest first, so a lower index is listed earlier.
        thread(&database.conn, &id, 10_000 - index as i64, bad);
        if bad {
            damaged_count += 1;
        } else {
            healthy.push(id);
        }
    }
    (database, healthy, damaged_count)
}

#[test]
fn a_damaged_thread_is_left_out_and_its_neighbours_are_listed() {
    // Given: a damaged thread between two healthy ones.
    let (database, healthy, _) = threads_with(|index| index == 1, 3);

    // When / Then: the ordinary read fails as a whole, the lenient read lists the others.
    assert!(database.threads_in_project(ROOT, None, 200).is_err());
    let (ids, skipped, _) = every_page(&database);
    assert_eq!(ids, healthy);
    assert_eq!(skipped, 1);
}

#[test]
fn damaged_threads_never_shorten_repeat_or_drop_a_page() {
    // Given: 520 threads with every 7th damaged, so every 200-thread page holds some.
    let (database, healthy, damaged) = threads_with(|index| index % 7 == 3, 520);

    // When
    let (ids, skipped, sizes) = every_page(&database);

    // Then: all the healthy threads, in order, once each, and a full page before the last.
    assert_eq!(ids, healthy);
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());
    assert_eq!(skipped as usize, damaged);
    assert_eq!(&sizes[..2], &[200, 200]);
}

#[test]
fn more_than_a_page_of_consecutive_damaged_threads_hides_nothing_after_them() {
    // Given: the 250 newest threads are damaged and 30 healthy ones follow.
    let (database, healthy, damaged) = threads_with(|index| index < 250, 280);

    // When
    let (ids, skipped, sizes) = every_page(&database);

    // Then
    assert_eq!(ids, healthy);
    assert_eq!(skipped as usize, damaged);
    assert_eq!(sizes, [30]);
}

#[test]
fn a_page_boundary_after_exactly_one_page_of_healthy_threads_ends() {
    // Given: exactly 200 healthy threads.
    let (database, healthy, _) = threads_with(|_| false, 200);

    // When / Then: one page, with no cursor into an empty page.
    let (ids, skipped, sizes) = every_page(&database);
    assert_eq!((ids, skipped, sizes), (healthy, 0, vec![200]));
}

#[test]
fn a_project_whose_every_thread_is_damaged_lists_none_and_ends() {
    // Given
    let (database, _, damaged) = threads_with(|_| true, 450);

    // When / Then
    let (ids, skipped, sizes) = every_page(&database);
    assert!(ids.is_empty());
    assert_eq!(skipped as usize, damaged);
    assert_eq!(sizes, [0]);
}

fn plan(conn: &Connection, thread: &str, progress: &dyn rusqlite::ToSql) {
    conn.execute(
        "INSERT INTO conversation_plans (plan_id, thread_id, revision, progress_json, updated_ns) \
         VALUES (?1, ?2, 1, ?3, 1)",
        params![format!("plan-{thread}"), thread, progress],
    )
    .unwrap();
}

#[test]
fn a_damaged_plan_row_is_left_out_of_the_leaf_counts() {
    // Given: a plan with a progress that is a BLOB between two healthy ones.
    let database = Database::open_in_memory().unwrap();
    let progress = serde_json::json!({
        "node_count": 3, "leaf_count": 2,
        "leaf_counts": {"pending": 1, "in_progress": 0, "completed": 1, "blocked": 0, "interrupted": 0},
        "weighted_ppm": {"pending": 0, "in_progress": 0, "completed": 0, "blocked": 0, "interrupted": 0},
    })
    .to_string();
    plan(&database.conn, "a", &progress);
    plan(&database.conn, "b", &blob());
    plan(&database.conn, "c", &progress);
    let ids: Vec<String> = ["a", "b", "c"].map(str::to_owned).into();

    // When / Then
    assert!(database.conversation_plan_leaf_counts(&ids).is_err());
    let counts = database
        .conversation_plan_leaf_counts_lenient(&ids)
        .unwrap();
    assert_eq!(counts.skipped, 1);
    let mut listed: Vec<_> = counts.value.keys().cloned().collect();
    listed.sort();
    assert_eq!(listed, ["a", "c"]);
}

fn saved_run(conn: &Connection, run: &str, name: &str, parent: Option<&str>) {
    let mut record = crate::repo::run_messages::fixtures::record(run);
    record.name = name.into();
    record.parent_run_id = parent.map(str::to_owned);
    crate::repo::run_messages::fixtures::insert(conn, &record, 0);
}

fn bind(conn: &Connection, run: &dyn rusqlite::ToSql, thread: &str, root: &str) {
    conn.execute(
        "INSERT INTO thread_runs (run_id, thread_id, root_run_id, depth) VALUES (?1, ?2, ?3, 0)",
        params![run, thread, root],
    )
    .unwrap();
}

fn request(conn: &Connection, id: &str, run: &dyn rusqlite::ToSql, parent: &str) {
    conn.execute(
        "INSERT INTO usage_requests (request_id, at_ns, provider, model, run_id, parent_run_id, \
         status) VALUES (?1, 1, 'openai', 'gpt', ?2, ?3, 'ok')",
        params![id, run, parent],
    )
    .unwrap();
}

fn run_ids(rows: Vec<crate::threads::ThreadRunRow>) -> Vec<String> {
    rows.into_iter().map(|row| row.run_id).collect()
}

#[test]
fn a_damaged_run_binding_is_left_out_of_the_thread_listing() {
    // Given: a thread whose bindings hold a run id that is a BLOB, between healthy runs.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    saved_run(conn, "root", "chat:Orchestrator:t", None);
    bind(conn, &"root", "t", "root");
    bind(conn, &blob(), "t", "root");
    saved_run(conn, "child", "explore", Some("root"));

    // When / Then
    assert!(database.runs_of_thread("t").is_err());
    let runs = database.runs_of_thread_lenient("t").unwrap();
    assert_eq!(runs.skipped, 1);
    assert_eq!(run_ids(runs.value), ["root", "child"]);
}

#[test]
fn a_ledger_child_whose_run_id_is_a_blob_does_not_hide_the_others() {
    // Given: a root whose usage requests name children, one of them a BLOB.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    saved_run(conn, "root", "chat:Orchestrator:t", None);
    bind(conn, &"root", "t", "root");
    request(conn, "r1", &"child-a", "root");
    request(conn, "r2", &"child-b", "root");
    request(conn, "r3", &blob(), "root");

    // When
    let runs = database.runs_of_thread_lenient("t").unwrap();

    // Then: the healthy children are listed, and the damaged one is counted.
    assert_eq!(run_ids(runs.value), ["root", "child-a", "child-b"]);
    assert_eq!(runs.skipped, 1);
}

fn ask(conn: &Connection, nonce: &str, run: &str) {
    crate::repo::user_questions::create_batch(
        conn,
        &[UserQuestion::new_single(
            nonce,
            run,
            run,
            "chat:Worker:t",
            &format!("question {nonce}"),
            vec!["A".into()],
            true,
        )],
    )
    .unwrap();
}

fn lane(conn: &Connection, lane_id: &str, thread_id: &str) {
    conn.execute(
        "INSERT INTO lanes (lane_id, thread_id, origin_thread_id, origin_run_id, creation_key, \
         request_hash, scope, policy, management_revision, brief_json, brief_revision, start_seed, \
         created_at_ns, updated_at_ns, last_activity_at_ns) \
         VALUES (?1, ?2, 'origin', 'origin-run', ?1, 'hash', 'lane', 'detached', 1, '{}', 1, 'seed', 1, 1, 1)",
        params![lane_id, thread_id],
    )
    .unwrap();
}

fn set_payload(conn: &Connection, id: &str, payload: &dyn rusqlite::ToSql) {
    conn.execute(
        "UPDATE user_questions SET payload = ?2 WHERE id = ?1",
        params![format!("question-{id}-0"), payload],
    )
    .unwrap();
}

fn question_ids(rows: Vec<(u64, UserQuestion)>) -> Vec<String> {
    rows.into_iter()
        .map(|(_, question)| {
            question
                .id
                .trim_start_matches("question-")
                .trim_end_matches("-0")
                .to_string()
        })
        .collect()
}

#[test]
fn a_damaged_question_is_left_out_and_the_order_of_the_others_is_kept() {
    // Given: five questions of one run; the 2nd has a payload that is not JSON, the 4th a BLOB.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    for id in ["q1", "q2", "q3", "q4", "q5"] {
        ask(conn, id, "run");
    }
    set_payload(conn, "q2", &"{not json");
    set_payload(conn, "q4", &blob());

    // When / Then
    // The plain reader never fails a run's restore over a damaged row either.
    let plain = database.user_questions_with_order_for_run("run").unwrap();
    assert_eq!(question_ids(plain), ["q1", "q3", "q5"]);
    let questions = database
        .user_questions_with_order_for_run_lenient("run")
        .unwrap();
    assert_eq!(questions.skipped, 2);
    assert_eq!(question_ids(questions.value), ["q1", "q3", "q5"]);
}

#[test]
fn a_question_with_a_damaged_route_is_left_out() {
    // Given: a question whose stored lane route is not JSON.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    ask(conn, "q1", "run");
    ask(conn, "q2", "run");
    lane(conn, "lane", "lane-thread");
    conn.execute(
        "INSERT INTO lane_question_routes (question_id, lane_id, requester_run_id, \
         requester_root_run_id, requester_thread_id, management_revision, routing_revision, payload) \
         VALUES ('question-q1-0', 'lane', 'run', 'run', 't', 1, 1, 'not json')",
        [],
    )
    .unwrap();

    // When / Then
    let questions = database
        .user_questions_with_order_for_run_lenient("run")
        .unwrap();
    assert_eq!(questions.skipped, 1);
    assert_eq!(question_ids(questions.value), ["q2"]);
}

#[test]
fn a_failure_inside_the_question_boundary_that_is_not_a_decode_failure_is_an_error() {
    // Given: the table the route of every question is read from is gone.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    ask(conn, "q1", "run");
    conn.execute_batch("DROP TABLE lane_question_routes")
        .unwrap();

    // When
    let error = database
        .user_questions_with_order_for_run_lenient("run")
        .unwrap_err();

    // Then: it is not counted as a skipped question.
    assert!(!error.is_data_decode_error(), "{error:?}");
    assert!(matches!(error, StorageError::Sqlite(_)));
}

fn receipt(conn: &Connection, id: &str, run: &str, provenance: &dyn rusqlite::ToSql, at: i64) {
    conn.execute(
        "INSERT INTO host_input_receipts (prompt_id, run_id, root_run_id, text, status, \
         accepted_at_ns, status_at_ns, provenance_json) \
         VALUES (?1, ?2, ?2, 'words', 'accepted', ?3, ?3, ?4)",
        params![id, run, at, provenance],
    )
    .unwrap();
}

#[test]
fn a_receipt_with_a_damaged_provenance_is_counted_and_the_others_keep_their_meaning() {
    // Given: a person's input, an agent's input, and three receipts whose provenance
    // is not JSON, is a BLOB, or is JSON of another shape.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    receipt(conn, "user", "run", &r#"{"kind":"user"}"#, 1);
    receipt(conn, "not-json", "run", &"{oops", 2);
    receipt(conn, "agent", "run", &r#"{"kind":"agent"}"#, 3);
    receipt(conn, "blob", "run", &blob(), 4);
    receipt(conn, "later-user", "run", &r#"{"kind":"user"}"#, 5);

    // When
    let headers = database.host_input_receipt_headers_lenient("run").unwrap();

    // Then: the ordinary read fails as a whole; the agent's input stays unlisted without
    // being counted, and the two that cannot be told apart are counted.
    assert!(database.host_input_receipt_headers("run").is_err());
    assert_eq!(headers.skipped, 2);
    let listed: Vec<_> = headers.value.iter().map(|h| h.prompt_id.as_str()).collect();
    assert_eq!(listed, ["user", "later-user"]);
}

fn submission(
    conn: &Connection,
    id: &str,
    provenance: &dyn rusqlite::ToSql,
    preview: &dyn rusqlite::ToSql,
) {
    conn.execute(
        "INSERT INTO host_chat_submissions (submission_id, fingerprint, run_id, provenance_json, \
         accepted_at_ns, edit_preview, edit_preview_truncated, edit_image_count, edit_attachment_count) \
         VALUES (?1, 'f', 'run', ?2, 1, ?3, 0, 0, 0)",
        params![id, provenance, preview],
    )
    .unwrap();
}

#[test]
fn a_damaged_submission_or_preview_is_left_out_of_its_batch() {
    // Given: three submissions; the middle one has a BLOB provenance and the last a BLOB preview.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    submission(conn, "a", &r#"{"kind":"user"}"#, &"preview a");
    submission(conn, "b", &blob(), &"preview b");
    submission(conn, "c", &r#"{"kind":"user"}"#, &blob());
    let ids: Vec<String> = ["a", "b", "c"].map(str::to_owned).into();

    // When
    let submissions = database.host_chat_submissions_lenient(&ids).unwrap();
    let previews = database.host_input_previews_lenient(&ids).unwrap();

    // Then
    assert!(database.host_chat_submissions(&ids).is_err());
    assert_eq!(submissions.skipped, 1);
    assert_eq!(submissions.value.len(), 2);
    assert!(database.host_input_previews(&ids).is_err());
    assert_eq!(previews.skipped, 1);
    let listed: Vec<_> = previews
        .value
        .iter()
        .map(|p| p.submission_id.as_str())
        .collect();
    assert_eq!(listed, ["a", "b"]);
}

fn vm_steps(conn: &Connection, work: impl FnOnce()) -> u64 {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let steps = Arc::new(AtomicU64::new(0));
    let count = steps.clone();
    conn.progress_handler(
        1,
        Some(move || {
            count.fetch_add(1, Ordering::Relaxed);
            false
        }),
    )
    .unwrap();
    work();
    conn.progress_handler(0, None::<fn() -> bool>).unwrap();
    steps.load(Ordering::Relaxed)
}

fn lenient_listing_cost(requests_per_run: usize) -> u64 {
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    saved_run(conn, "root", "chat:Orchestrator:t", None);
    for child in 0..20 {
        for copy in 0..requests_per_run {
            request(
                conn,
                &format!("req-{child}-{copy}"),
                &format!("child-{child}"),
                "root",
            );
        }
    }
    let mut listed = 0;
    let steps = vm_steps(conn, || {
        listed = database.runs_of_thread_lenient("t").unwrap().value.len();
    });
    assert_eq!(listed, 21);
    steps
}

#[test]
fn the_lenient_listing_does_not_follow_the_number_of_ledger_requests() {
    // Given / When: the same 20 ledger-only runs with 2 and with 400 requests each, read
    // by the statement the projection runs.
    let few = lenient_listing_cost(2);
    let many = lenient_listing_cost(400);

    // Then: the work follows the runs, not the 200x more request rows.
    assert!(few > 0, "the profiler must observe the listing");
    assert!(
        many <= few * 2,
        "200x requests per run changed the VM steps from {few} to {many}"
    );
}

#[test]
fn a_thread_whose_reminder_aggregate_does_not_decode_is_left_out() {
    // Given: two threads with a scheduled reminder; the due time of the second is a BLOB.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    for (id, due) in [
        ("a", Box::new(300_i64) as Box<dyn rusqlite::ToSql>),
        ("b", Box::new(blob())),
    ] {
        conn.execute(
            "INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,\
             creation_key,time_spec,state,revision) \
             VALUES (?1,'p',?1,0,?2,'work','human',?1,'{}','scheduled',1)",
            params![id, due],
        )
        .unwrap();
    }
    let ids: Vec<String> = ["a", "b"].map(str::to_owned).into();

    // When / Then
    assert!(database.reminder_counts(&ids).is_err());
    let counts = database.reminder_counts_lenient(&ids).unwrap();
    assert_eq!(counts.skipped, 1);
    assert_eq!(counts.value.keys().collect::<Vec<_>>(), ["a"]);
    assert_eq!(counts.value["a"].active, 1);
}

#[test]
fn the_receipt_headers_carry_the_reason_an_input_was_dropped() {
    // Given: a dropped input with a reason, and an accepted one without.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    receipt(conn, "refused", "run", &r#"{"kind":"user"}"#, 1);
    receipt(conn, "accepted", "run", &r#"{"kind":"user"}"#, 2);
    conn.execute(
        "UPDATE host_input_receipts SET status='dropped', reason=?1 WHERE prompt_id='refused'",
        [crate::INTAKE_UNVERIFIED],
    )
    .unwrap();

    // When / Then: both reads return it.
    let strict = database.host_input_receipt_headers("run").unwrap();
    let lenient = database.host_input_receipt_headers_lenient("run").unwrap();
    assert_eq!(lenient.skipped, 0);
    assert_eq!(strict, lenient.value);
    let reasons: Vec<_> = strict
        .iter()
        .map(|header| (header.prompt_id.as_str(), header.reason.as_deref()))
        .collect();
    assert_eq!(
        reasons,
        [("refused", Some("intake_unverified")), ("accepted", None)]
    );
}

fn root_start(conn: &Connection, run: &dyn rusqlite::ToSql, thread: &str) {
    conn.execute(
        "INSERT INTO thread_root_starts(run_id, thread_id, intake_generation, created_at_ns) \
         VALUES (?1, ?2, NULL, 1)",
        params![run, thread],
    )
    .unwrap();
}

#[test]
fn the_root_starts_of_a_page_of_threads_are_read_apart_and_a_damaged_row_is_counted() {
    // Given: two threads with recorded roots, one more thread's start whose run is a BLOB, and
    // a thread outside the page.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    root_start(conn, &"run-a1", "a");
    root_start(conn, &"run-a2", "a");
    root_start(conn, &"run-b1", "b");
    root_start(conn, &blob(), "b");
    root_start(conn, &"run-c1", "c");
    let page: Vec<String> = ["a", "b", "none"].map(str::to_owned).into();

    // When
    let starts = database.thread_root_starts_of_lenient(&page).unwrap();

    // Then: the order of a thread's runs is not part of the answer.
    assert_eq!(starts.skipped, 1);
    let mut found: Vec<_> = starts
        .value
        .into_iter()
        .map(|(thread, mut runs)| {
            runs.sort();
            (thread, runs)
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            (
                "a".to_owned(),
                vec!["run-a1".to_owned(), "run-a2".to_owned()]
            ),
            ("b".to_owned(), vec!["run-b1".to_owned()]),
        ]
    );
}
