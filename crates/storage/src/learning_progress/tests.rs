use super::*;
use crate::repo::run_messages::fixtures::{insert, record};
use serde_json::{Value, json};

fn hash(n: u8) -> MessageHash {
    [n; 32]
}

fn hashes(values: &[u8]) -> Vec<MessageHash> {
    values.iter().copied().map(hash).collect()
}

#[test]
fn a_message_is_known_only_at_its_own_ordinal() {
    // Given: two observed messages
    let observed = hashes(&[1, 2]);
    // When/Then: nothing is new for the same history, an append is new, and text that
    // repeats an earlier message is still new at a new ordinal
    assert!(unobserved(&observed, &hashes(&[1, 2])).is_empty());
    assert_eq!(unobserved(&observed, &hashes(&[1, 2, 3])), [2]);
    assert_eq!(unobserved(&observed, &hashes(&[1, 2, 1])), [2]);
    assert_eq!(unobserved(&observed, &hashes(&[1, 2, 1, 2])), [2, 3]);
    // A changed hash at an old ordinal is new; the unchanged ordinal after it is not.
    assert_eq!(unobserved(&hashes(&[1, 2, 3]), &hashes(&[1, 9, 3])), [1]);
    assert_eq!(unobserved(&[], &hashes(&[4, 5])), [0, 1]);
}

#[test]
fn a_rebuilt_history_keeps_its_shifted_tail_only_when_that_is_unambiguous() {
    // Given: something was inserted before the observed tail
    assert_eq!(unobserved(&hashes(&[1, 2, 3]), &hashes(&[1, 9, 2, 3])), [1]);
    // When the tail also appears again later, the shift cannot be told from an append.
    assert_eq!(
        unobserved(&hashes(&[1, 2, 3, 4]), &hashes(&[1, 2, 9, 3, 4, 3, 4])),
        [2, 3, 4, 5, 6]
    );
}

fn message(text: &str) -> Value {
    json!({"role":"user","content":[{"type":"text","text":text}]})
}

fn save(db: &Database, id: &str, parent: Option<&str>, texts: &[&str], revision: u64) {
    let mut row = record(id);
    row.parent_run_id = parent.map(Into::into);
    row.messages_json =
        json!(texts.iter().map(|text| message(text)).collect::<Vec<_>>()).to_string();
    insert(&db.conn, &row, revision);
}

fn bind(db: &Database, run: &str, thread: &str) {
    db.conn
        .execute(
            "INSERT INTO thread_runs(run_id, thread_id, root_run_id, depth) VALUES(?1, ?2, ?1, 0)",
            params![run, thread],
        )
        .unwrap();
}

fn write(db: &Database, writes: &[ProgressWrite]) -> bool {
    let tx =
        Transaction::new_unchecked(&db.conn, rusqlite::TransactionBehavior::Immediate).unwrap();
    if !matches_stored(&tx, writes).unwrap() {
        return false;
    }
    apply(&tx, writes).unwrap();
    tx.commit().unwrap();
    true
}

fn diff(db: &Database, root: &str) -> Box<BoundaryDiff> {
    match db.learning_boundary_plan(root, true).unwrap() {
        BoundaryPlan::Diff(diff) => diff,
        BoundaryPlan::Unchanged => panic!("expected a diff, found nothing new"),
        BoundaryPlan::Baseline(_) => panic!("expected a diff, found a baseline"),
    }
}

fn unchanged(db: &Database, root: &str) -> bool {
    matches!(
        db.learning_boundary_plan(root, true).unwrap(),
        BoundaryPlan::Unchanged
    )
}

fn selected(diff: &BoundaryDiff, run: &str) -> Vec<usize> {
    diff.window
        .runs
        .iter()
        .find(|window| window.run_id == run)
        .map(|window| {
            window
                .messages
                .iter()
                .map(|(ordinal, _)| *ordinal)
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_second_pass_takes_only_what_was_added_and_a_resave_adds_nothing() {
    let db = Database::open_in_memory().unwrap();
    save(&db, "root", None, &["a", "b"], 1);
    let first = diff(&db, "root");
    assert_eq!(selected(&first, "root"), [0, 1]);
    assert!(write(&db, std::slice::from_ref(&first.progress)));
    assert!(unchanged(&db, "root"));

    // Given: a new revision with identical messages (a resave or a compaction)
    save(&db, "root", None, &["a", "b"], 2);
    assert!(unchanged(&db, "root"), "a resave is not new work");

    // When: a user message with the same text as an earlier one is appended
    save(&db, "root", None, &["a", "b", "a"], 3);
    let second = diff(&db, "root");
    // Then: it is new, and only it
    assert_eq!(selected(&second, "root"), [2]);
    assert_ne!(first.digest, second.digest);
    assert!(write(&db, std::slice::from_ref(&second.progress)));
    assert!(unchanged(&db, "root"));

    // And: a message rewritten in place is new again
    save(&db, "root", None, &["a", "b2", "a"], 4);
    assert_eq!(selected(&diff(&db, "root"), "root"), [1]);
}

#[test]
fn an_unchanged_child_is_not_offered_again_and_a_changed_one_is() {
    let db = Database::open_in_memory().unwrap();
    save(&db, "root", None, &["a"], 1);
    save(&db, "child", Some("root"), &["c1"], 1);
    let first = diff(&db, "root");
    assert_eq!(selected(&first, "child"), [0]);
    assert!(write(&db, std::slice::from_ref(&first.progress)));

    save(&db, "child", Some("root"), &["c1", "c2"], 2);
    let next = diff(&db, "root");
    assert_eq!(selected(&next, "child"), [1]);
    assert!(selected(&next, "root").is_empty());
}

#[test]
fn progress_is_a_compare_and_swap_and_a_merge_never_goes_back() {
    let db = Database::open_in_memory().unwrap();
    save(&db, "root", None, &["a", "b"], 1);
    let first = diff(&db, "root");
    let stale = first.progress.clone();
    assert!(write(&db, &[first.progress]));
    assert!(
        !write(&db, &[stale]),
        "a second writer that read no progress must not overwrite the first"
    );

    // A merge (a Goal or a Done) keeps a run stored at a newer revision.
    save(&db, "root", None, &["a", "b", "c"], 2);
    let newer = diff(&db, "root");
    assert!(write(&db, &[newer.progress]));
    let mut older = ProgressWrite {
        root: "root".into(),
        expected_revision: None,
        runs: vec![ProgressRun {
            run_id: "root".into(),
            snapshot_revision: 1,
            hashes: hashes(&[1]),
            accepted: vec![true],
        }],
    };
    assert!(write(&db, &[older.clone()]));
    assert!(unchanged(&db, "root"), "the newer observation survives");
    older.runs[0].snapshot_revision = 9;
    assert!(write(&db, &[older]));
    assert!(
        !unchanged(&db, "root"),
        "a newer merge replaces the run's observation"
    );
}

#[test]
fn a_successor_root_continues_its_thread_and_an_unmatched_one_is_a_baseline() {
    let db = Database::open_in_memory().unwrap();
    for (run, thread) in [
        ("old", "t"),
        ("next", "t"),
        ("stranger", "t"),
        ("other", "u"),
    ] {
        bind(&db, run, thread);
    }
    save(&db, "old", None, &["a", "b"], 1);
    assert!(write(&db, &[diff(&db, "old").progress]));

    // Given: a successor that carries the old history and adds to it
    save(&db, "next", None, &["a", "b", "c"], 1);
    assert_eq!(selected(&diff(&db, "next"), "next"), [2]);

    // Given: a root of the same thread that shares nothing with the earlier one
    save(&db, "stranger", None, &["x", "y"], 1);
    let BoundaryPlan::Baseline(baseline) = db.learning_boundary_plan("stranger", true).unwrap()
    else {
        panic!("an unmatched successor must be recorded, not replayed");
    };
    assert!(baseline.runs[0].accepted.iter().all(|taken| !taken));
    assert!(write(&db, &[baseline]));
    assert!(unchanged(&db, "stranger"));
    save(&db, "stranger", None, &["x", "y", "z"], 2);
    assert_eq!(selected(&diff(&db, "stranger"), "stranger"), [2]);

    // Given: another thread's root with the same texts has no earlier progress to use
    save(&db, "other", None, &["a", "b"], 1);
    assert_eq!(selected(&diff(&db, "other"), "other"), [0, 1]);
}

#[test]
fn a_done_without_inheritance_ignores_an_earlier_root() {
    let db = Database::open_in_memory().unwrap();
    bind(&db, "old", "t");
    bind(&db, "next", "t");
    save(&db, "old", None, &["a"], 1);
    assert!(write(&db, &[diff(&db, "old").progress]));
    save(&db, "next", None, &["z"], 1);
    let BoundaryPlan::Diff(diff) = db.learning_boundary_plan("next", false).unwrap() else {
        panic!("without inheritance the whole root is new");
    };
    assert_eq!(selected(&diff, "next"), [0]);
}

#[test]
fn a_goal_window_records_what_it_took_and_a_later_pass_continues_after_it() {
    let db = Database::open_in_memory().unwrap();
    save(&db, "root", None, &["a", "b"], 1);
    let (window, writes) = db.learning_window_with_progress("root", &[]).unwrap();
    assert_eq!(window.runs[0].messages.len(), 2);
    assert_eq!(writes[0].expected_revision, None);
    assert!(write(&db, &writes));
    assert!(unchanged(&db, "root"));
    assert!(db.learning_progress_exists("root").unwrap());
    assert!(!db.learning_progress_exists("elsewhere").unwrap());
}
