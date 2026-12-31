use providers::{ContentBlock, Message, Role};
use serde_json::{Value, json};
use storage::resume_intent::REPLAY_SECRET_REASON;
use storage::thread_index::SnapshotApiError;

use super::test_support::CAUSE;
use super::*;
use crate::restore::RunRestoreDescriptor;

fn sqlite(code: std::ffi::c_int) -> StorageError {
    StorageError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(code),
        None,
    ))
}

/// A SQLITE_FULL raised by SQLite itself, not built by hand.
fn real_full() -> StorageError {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT);
         INSERT INTO t(id) VALUES(9223372036854775807);",
    )
    .unwrap();
    db.execute("INSERT INTO t(id) VALUES(NULL)", [])
        .unwrap_err()
        .into()
}

fn real_abort() -> StorageError {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE t(id INTEGER);
         CREATE TRIGGER refused BEFORE INSERT ON t BEGIN SELECT RAISE(ABORT, 'no'); END;",
    )
    .unwrap();
    db.execute("INSERT INTO t(id) VALUES(1)", [])
        .unwrap_err()
        .into()
}

#[test]
fn a_storage_failure_is_classed_by_what_failed() {
    use PersistenceClass::{Other, StorageBusy, StorageFull, StorageIo, WriterClosed};
    let cases = [
        (real_full(), StorageFull),
        (sqlite(rusqlite::ffi::SQLITE_IOERR), StorageIo),
        (sqlite(rusqlite::ffi::SQLITE_BUSY), StorageBusy),
        (sqlite(rusqlite::ffi::SQLITE_LOCKED), StorageBusy),
        (StorageError::WriterClosed, WriterClosed),
        (real_abort(), Other),
        (StorageError::Io(CAUSE.into()), Other),
    ];
    for (error, class) in cases {
        let text = error.to_string();
        let admission = EndCause::from_admission(&AdmissionError::Storage(error));
        assert_eq!((admission.class, admission.text), (class, text));
    }
    let snapshot = SnapshotError::Storage(real_full());
    let cause = EndCause::from_snapshot(&snapshot, None);
    assert_eq!(cause.class, StorageFull);
    assert_eq!(cause.text, snapshot.to_string());
    let through_api = AdmissionError::Snapshot(SnapshotApiError::Storage(real_full()));
    assert_eq!(EndCause::from_admission(&through_api).class, StorageFull);
    for error in [
        AdmissionError::Snapshot(SnapshotApiError::InvalidSnapshot),
        AdmissionError::Invalid("stale".into()),
    ] {
        assert_eq!(EndCause::from_admission(&error).class, Other);
    }
}

#[test]
fn a_refused_tool_intent_keeps_the_class_of_the_remembered_failure() {
    let sticky = EndCause::from_admission(&AdmissionError::Storage(real_full()));
    let refused = SnapshotError::ResumeIntent(sticky.text.clone());
    let cause = EndCause::from_snapshot(&refused, Some(&sticky));
    assert_eq!(cause.class, PersistenceClass::StorageFull);
    assert_eq!(cause.text, refused.to_string());
    assert_eq!(
        EndCause::from_snapshot(&refused, None).class,
        PersistenceClass::Other
    );
    assert_eq!(
        EndCause::from_snapshot(&SnapshotError::RevisionUnknown, Some(&sticky)).class,
        PersistenceClass::Other
    );
}

// Given: the intent write that follows a committed snapshot failed, on storage or as invalid
// When: the cause is made from it, with and without a remembered failure
// Then: a storage failure is classed by its own type and an invalid write as a refused intent
//       is, and both read exactly as a refused intent does
#[test]
fn an_intent_failure_after_the_commit_is_classed_by_its_cause_and_reads_as_before() {
    use PersistenceClass::{Other, StorageBusy, StorageFull};
    let sticky = EndCause::from_admission(&AdmissionError::Storage(real_full()));
    let busy = EndCause::from_snapshot(
        &SnapshotError::IntentAfterCommit {
            cause: AdmissionError::Storage(sqlite(rusqlite::ffi::SQLITE_BUSY)),
        },
        Some(&sticky),
    );
    assert_eq!(busy.class, StorageBusy, "its own type, not the sticky one");

    for (cause, class, remembered) in [
        (
            AdmissionError::Storage(real_full()),
            StorageFull,
            StorageFull,
        ),
        (
            AdmissionError::Snapshot(SnapshotApiError::Storage(real_full())),
            StorageFull,
            StorageFull,
        ),
        (AdmissionError::Invalid("stale".into()), Other, StorageFull),
    ] {
        let before = SnapshotError::ResumeIntent(cause.to_string()).to_string();
        let after = SnapshotError::IntentAfterCommit { cause };
        let alone = EndCause::from_snapshot(&after, None);
        assert_eq!((alone.class, alone.text), (class, before.clone()));
        let with_sticky = EndCause::from_snapshot(&after, Some(&sticky));
        assert_eq!((with_sticky.class, with_sticky.text), (remembered, before));
    }
}

#[test]
fn only_the_saved_form_is_redacted_flattened_and_bounded() {
    // Assembled here so that no credential-shaped literal sits in the source.
    let secret = format!("ghp_{}", "a1B2".repeat(9));
    let text = format!("write refused {secret}\n{}", "é".repeat(2048));
    let cause = EndCause {
        class: PersistenceClass::StorageIo,
        text: text.clone(),
    };
    let saved = cause.for_record();
    assert_eq!(saved.class, PersistenceClass::StorageIo);
    assert!(saved.text.starts_with("write refused "), "{}", saved.text);
    assert!(!saved.text.contains(&secret));
    assert!(!saved.text.contains(char::is_control));
    assert!((SAVED_TEXT_MAX_BYTES - 1..=SAVED_TEXT_MAX_BYTES).contains(&saved.text.len()));
    assert_eq!(saved.for_record(), saved);
    assert_eq!(cause.text, text);
}

#[test]
fn a_shown_reason_never_reads_as_a_control_reason() {
    let controls = [
        event_bus::CANCELLED_REASON,
        "snapshot_consumed",
        REPLAY_SECRET_REASON,
    ];
    for text in controls.into_iter().chain(["", CAUSE]) {
        let shown = EndCause {
            class: PersistenceClass::Other,
            text: text.into(),
        }
        .shown_reason();
        assert!(shown.starts_with(SAVED_END_CAUSE_PREFIX));
        assert!(!SAVED_END_CAUSE_PREFIX.is_empty());
        assert!(!controls.contains(&shown.as_str()));
    }
}

fn descriptor_json() -> Value {
    json!({
        "role": "worker", "name": null, "parent_run_id": null, "interactive": false,
        "keep_alive": false, "category": null, "load_skills": [], "model_preference": null,
        "restorable": true, "non_restorable_reason": null
    })
}

fn record(run: RunId, end_cause: Option<Value>) -> storage::RunContextRecord {
    let mut descriptor = descriptor_json();
    if let Some(end_cause) = end_cause {
        descriptor["end_cause"] = end_cause;
    }
    let messages = vec![Message {
        role: Role::User,
        content: vec![ContentBlock::Text { text: "go".into() }],
    }];
    storage::RunContextRecord {
        run_id: run.to_string(),
        role: "worker".into(),
        name: "worker".into(),
        parent_run_id: None,
        config_json: descriptor.to_string(),
        messages_json: serde_json::to_string(&messages).unwrap(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Error".into(),
        restorable: true,
        updated_at_ns: 1,
        host_inputs_json: "[]".into(),
    }
}

#[test]
fn a_saved_cause_is_taken_over_only_by_the_run_that_owns_the_record() {
    let (owner, other) = (RunId::new(1), RunId::new(2));
    let saved = json!({"class": "storage_full", "text": CAUSE});
    let restored = RestoredState::from_record(&record(owner, Some(saved))).unwrap();
    let cause = EndCause {
        class: PersistenceClass::StorageFull,
        text: CAUSE.into(),
    };
    assert_eq!(inherited(Some(&restored), owner), Some(cause));
    assert_eq!(inherited(Some(&restored), other), None);
    assert_eq!(inherited(None, owner), None);
}

#[test]
fn a_record_without_a_cause_is_written_back_without_one() {
    let descriptor: RunRestoreDescriptor = serde_json::from_value(descriptor_json()).unwrap();
    let written = serde_json::to_string(&descriptor).unwrap();
    assert!(!written.contains("end_cause"), "{written}");
    let again: RunRestoreDescriptor = serde_json::from_str(&written).unwrap();
    assert_eq!(serde_json::to_string(&again).unwrap(), written);
}

#[test]
fn an_unreadable_or_unknown_cause_leaves_the_record_restorable() {
    let run = RunId::new(1);
    let unknown = json!({"class": "storage_melted", "text": "x"});
    let restored = RestoredState::from_record(&record(run, Some(unknown))).unwrap();
    assert_eq!(
        inherited(Some(&restored), run).map(|cause| cause.class),
        Some(PersistenceClass::Other)
    );
    for damaged in [
        json!(null),
        json!("disk full"),
        json!(5),
        json!({"class": 3, "text": "x"}),
        json!({"class": "other"}),
    ] {
        let restored = RestoredState::from_record(&record(run, Some(damaged.clone()))).unwrap();
        assert_eq!(inherited(Some(&restored), run), None, "{damaged}");
    }
}
