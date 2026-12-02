use std::error::Error;

use storage::thread_index::{ExtractionError, ProvenanceUnknownReason, SnapshotApiError};
use storage::{Database, FailureClass, RunContextRecord, Storage, StorageConfig, StorageError};

fn sources<'a>(error: &'a (dyn Error + 'static)) -> Vec<&'a (dyn Error + 'static)> {
    let mut chain = Vec::new();
    let mut next = error.source();
    while let Some(source) = next {
        chain.push(source);
        next = source.source();
    }
    chain
}

#[test]
fn a_storage_failure_and_a_lost_cas_keep_their_own_errors() {
    let sqlite = StorageError::Sqlite(rusqlite::Error::QueryReturnedNoRows);
    let converted = StorageError::from(SnapshotApiError::Storage(sqlite));
    assert!(matches!(
        converted,
        StorageError::Sqlite(rusqlite::Error::QueryReturnedNoRows)
    ));
    assert!(
        converted
            .source()
            .is_some_and(|source| source.is::<rusqlite::Error>())
    );
    assert_eq!(
        StorageError::from(SnapshotApiError::Storage(StorageError::WriterClosed)),
        StorageError::WriterClosed
    );
    assert_eq!(
        StorageError::from(SnapshotApiError::RevisionConflict),
        StorageError::StaleMutation
    );
}

#[test]
fn a_rejected_snapshot_keeps_its_cause_down_to_the_extraction_error() {
    let invalid = StorageError::from(SnapshotApiError::InvalidSnapshot);
    assert!(matches!(invalid, StorageError::SnapshotValidation(_)));
    let chain = sources(&invalid);
    assert_eq!(chain.len(), 1);
    assert_eq!(
        chain[0].downcast_ref::<SnapshotApiError>(),
        Some(&SnapshotApiError::InvalidSnapshot)
    );

    let extraction = ExtractionError::ProvenanceUnknown(ProvenanceUnknownReason::LegacyUnproven);
    let provenance = StorageError::from(SnapshotApiError::InvalidProvenance(extraction));
    assert!(matches!(provenance, StorageError::SnapshotValidation(_)));
    let chain = sources(&provenance);
    assert_eq!(chain.len(), 2);
    assert_eq!(
        chain[0].downcast_ref::<SnapshotApiError>(),
        Some(&SnapshotApiError::InvalidProvenance(extraction))
    );
    assert_eq!(
        chain[1].downcast_ref::<ExtractionError>(),
        Some(&extraction)
    );
    assert_ne!(invalid, provenance);

    let declined = StorageError::from(SnapshotApiError::CommitDeclined);
    assert!(matches!(declined, StorageError::SnapshotValidation(_)));
    assert_eq!(
        sources(&declined)[0].downcast_ref::<SnapshotApiError>(),
        Some(&SnapshotApiError::CommitDeclined)
    );
}

#[test]
fn a_rejected_snapshot_is_classified_like_the_serialization_error_it_replaces() {
    for error in [
        StorageError::from(SnapshotApiError::InvalidSnapshot),
        StorageError::from(SnapshotApiError::InvalidProvenance(
            ExtractionError::InvalidJson,
        )),
        StorageError::from(SnapshotApiError::CommitDeclined),
    ] {
        assert!(error.is_data_decode_error(), "{error}");
        assert!(error.is_content_rejection(), "{error}");
        assert_eq!(error.class(), FailureClass::Other);
    }
    // A storage failure or a lost CAS is not bad data, however it reached the conversion.
    for error in [
        StorageError::from(SnapshotApiError::Storage(StorageError::WriterClosed)),
        StorageError::from(SnapshotApiError::Storage(StorageError::Sqlite(
            rusqlite::Error::InvalidQuery,
        ))),
        StorageError::from(SnapshotApiError::RevisionConflict),
    ] {
        assert!(!error.is_data_decode_error(), "{error}");
        assert!(!error.is_content_rejection(), "{error}");
    }
}

#[test]
fn an_unparseable_snapshot_is_refused_without_echoing_it_or_overwriting_the_prior_row() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("invalid-snapshot.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let secret = ["sk-", &"A".repeat(40)].concat();
    let mut record = RunContextRecord {
        run_id: "run-1".into(),
        role: "Worker".into(),
        name: "chat:Worker:test".into(),
        parent_run_id: None,
        config_json: "{}".into(),
        messages_json: "[]".into(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Checkpoint".into(),
        restorable: true,
        updated_at_ns: 1,
        host_inputs_json: "[]".into(),
    };
    storage.handle().upsert_run_context(&record).unwrap();
    let db = Database::open(&config).unwrap();
    let prior = db.run_context("run-1").unwrap().unwrap();

    record.messages_json = format!("[{{\"not json {secret}");
    let error = storage.handle().upsert_run_context(&record).unwrap_err();
    assert!(
        matches!(error, StorageError::SnapshotValidation(_)),
        "{error:?}"
    );
    assert_eq!(
        sources(&error)[0].downcast_ref::<SnapshotApiError>(),
        Some(&SnapshotApiError::InvalidSnapshot)
    );
    assert!(!error.to_string().contains(&secret));
    assert!(!format!("{error:?}").contains(&secret));
    assert_eq!(db.run_context("run-1").unwrap().unwrap(), prior);
}
