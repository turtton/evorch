use super::*;
use crate::workspace::tests::git;

const CANDIDATE: &str = "[agents.worker.generation]\ntemperature = 0.2\n";

async fn replayable(fixture: &Fixture, thread: &str) -> (bool, Option<String>) {
    let list = fixture.json("eval_list_threads", json!({})).await;
    let listed = list["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["thread_id"] == thread)
        .unwrap()
        .clone();
    let inspected = fixture
        .json("eval_inspect_thread", json!({"thread_id": thread}))
        .await;
    assert_eq!(
        listed["replayable"], inspected["replayable"],
        "{listed} {inspected}"
    );
    assert_eq!(listed["not_replayable"], inspected["not_replayable"]);
    (
        listed["replayable"].as_bool().unwrap(),
        listed["not_replayable"].as_str().map(str::to_owned),
    )
}

#[tokio::test]
async fn a_thread_whose_source_repository_or_commit_is_gone_is_not_replayable_and_cannot_start() {
    // Given: a pinned sample of a thread whose recorded commit is present.
    let fixture = Fixture::new();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "the bug").await;
    assert_eq!(replayable(&fixture, "thread-1").await, (true, None));
    let source = fixture.recorded.source.root();

    // When: the repository moves on (the recorded commit stays), then is
    // replaced by one that lacks the commit, then loses its .git, then sits
    // inside another repository, then is deleted.
    std::fs::write(source.join("later.txt"), "later\n").unwrap();
    git(&source, &["add", "later.txt"]);
    git(&source, &["commit", "--quiet", "-m", "later"]);
    let moved = replayable(&fixture, "thread-1").await;

    let kept = fixture.recorded.source.dir.path().join("kept.git");
    std::fs::rename(source.join(".git"), &kept).unwrap();
    git(&source, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(source.join("other.txt"), "other\n").unwrap();
    git(&source, &["add", "other.txt"]);
    git(&source, &["commit", "--quiet", "-m", "unrelated"]);
    let no_commit = replayable(&fixture, "thread-1").await;

    std::fs::remove_dir_all(source.join(".git")).unwrap();
    let outer = fixture.recorded.source.dir.path();
    git(outer, &["init", "--quiet", "--initial-branch=main"]);
    let nested = replayable(&fixture, "thread-1").await;

    std::fs::remove_dir_all(outer.join(".git")).unwrap();
    std::fs::remove_dir_all(&source).unwrap();
    let gone = replayable(&fixture, "thread-1").await;

    // Then: only the moved head is still replayable; every other state names its reason.
    assert_eq!(moved, (true, None));
    assert!(!no_commit.0 && no_commit.1.unwrap().contains("head commit"));
    assert!(!nested.0 && nested.1.unwrap().contains("lies inside"));
    assert!(!gone.0 && gone.1.unwrap().contains("does not exist"));

    // And: saving the sample again and starting an evaluation are refused with
    // the reason, before any group or provider call.
    let saved = fixture
        .call(
            "eval_save_sample",
            json!({"thread_id": "thread-1", "problem": "the bug", "focus_roles": ["worker"]}),
        )
        .await;
    assert!(
        saved.is_error && saved.content.contains("does not exist"),
        "{}",
        saved.content
    );
    let started = fixture
        .call_in_run(
            "eval_start",
            json!({"thread_id": "thread-1", "candidate": CANDIDATE}),
        )
        .await;
    assert!(
        started.is_error && started.content.contains("does not exist"),
        "{}",
        started.content
    );
    assert!(!fixture.user.path().join("eval").exists());
    let removed = fixture
        .call("eval_remove_sample", json!({"thread_id": "thread-1"}))
        .await;
    assert!(
        !removed.is_error,
        "the sample can still be inspected and removed: {}",
        removed.content
    );
}

#[tokio::test]
async fn a_sample_that_cannot_be_read_hides_only_its_own_row() {
    // Given: two threads with pinned samples, one of which is made unreadable
    // (as a sample saved by a build with another check type would be).
    let fixture = Fixture::new();
    fixture.thread("thread-1").await;
    fixture.thread("thread-2").await;
    fixture.pin("thread-1", "first").await;
    fixture.pin("thread-2", "second").await;
    fixture.recorded.storage.handle().checkpoint_now().unwrap();
    let path = fixture.recorded.config.db_path.clone();
    let mut bytes = std::fs::read(&path).unwrap();
    let wanted = br#""kind":"failure""#;
    let at = bytes
        .windows(wanted.len())
        .position(|window| window == wanted)
        .expect("the sample spec is in the database file after a checkpoint");
    bytes[at..at + wanted.len()].copy_from_slice(br#""kind":"xxxxxxx""#);
    std::fs::write(&path, bytes).unwrap();

    // When: threads are listed and each is inspected.
    let list = fixture.json("eval_list_threads", json!({})).await;
    let rows = list["threads"].as_array().unwrap();
    let broken: Vec<_> = rows
        .iter()
        .filter(|row| row.get("sample_error").is_some())
        .collect();
    let fine: Vec<_> = rows
        .iter()
        .filter(|row| row["sample"].is_object())
        .collect();

    // Then: exactly one row carries the error and the other keeps its sample.
    assert_eq!((broken.len(), fine.len()), (1, 1), "{list}");
    assert!(broken[0]["sample"].is_null());
    assert!(
        broken[0]["sample_error"]
            .as_str()
            .unwrap()
            .contains("cannot be read")
    );
    let bad = broken[0]["thread_id"].as_str().unwrap();
    let inspected = fixture
        .json("eval_inspect_thread", json!({"thread_id": bad}))
        .await;
    assert!(inspected["sample_error"].is_string(), "{inspected}");
    assert_eq!(inspected["replayable"], true);
    let started = fixture
        .call_in_run(
            "eval_start",
            json!({"thread_id": bad, "candidate": CANDIDATE}),
        )
        .await;
    assert!(
        started.is_error,
        "a damaged sample is not run as if there were none"
    );
    assert!(!fixture.user.path().join("eval").exists());
}
