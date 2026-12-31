//! Why a run ended on a failed durable write: typed while the run lives, and saved with its
//! Error snapshot so that it can still be shown after a restart (#2086).

use std::error::Error;

use serde::{Deserialize, Deserializer, Serialize};
use storage::StorageError;

use crate::RunId;
use crate::quiesce::AdmissionError;
use crate::restore::{RestoredState, SnapshotError};

/// Fixed lead of a saved cause shown as a run's reason. Control decisions compare reasons
/// exactly ("cancelled", "snapshot_consumed", the replay refusal), so a saved text is never
/// shown as a reason on its own.
pub(crate) const SAVED_END_CAUSE_PREFIX: &str = "保存の失敗で終了しました: ";

/// Upper bound of the saved text.
const SAVED_TEXT_MAX_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EndCause {
    pub class: PersistenceClass,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PersistenceClass {
    StorageFull,
    StorageIo,
    StorageBusy,
    WriterClosed,
    /// Also reads a class this build does not know.
    #[serde(other)]
    Other,
}

/// A cause read from a saved record, with the run that record belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedEndCause {
    pub owner: String,
    pub cause: EndCause,
}

/// The class of the first storage failure in the source chain of `error`.
fn classify(error: &(dyn Error + 'static)) -> PersistenceClass {
    let mut next = Some(error);
    while let Some(error) = next {
        if matches!(
            error.downcast_ref::<StorageError>(),
            Some(StorageError::WriterClosed)
        ) {
            return PersistenceClass::WriterClosed;
        }
        if let Some(sqlite) = error.downcast_ref::<rusqlite::Error>() {
            return match sqlite.sqlite_error_code() {
                Some(rusqlite::ErrorCode::DiskFull) => PersistenceClass::StorageFull,
                Some(rusqlite::ErrorCode::SystemIoFailure) => PersistenceClass::StorageIo,
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                    PersistenceClass::StorageBusy
                }
                _ => PersistenceClass::Other,
            };
        }
        next = error.source();
    }
    PersistenceClass::Other
}

impl EndCause {
    pub(crate) fn from_admission(error: &AdmissionError) -> Self {
        let class = match error {
            AdmissionError::Storage(error) => classify(error),
            AdmissionError::Snapshot(error) => classify(error),
            AdmissionError::Invalid(_) => PersistenceClass::Other,
        };
        Self {
            class,
            text: error.to_string(),
        }
    }

    /// `sticky` is the failure the run remembers from an earlier intent write: the tool
    /// intent is then refused with that failure's text, which no longer has its type.
    pub(crate) fn from_snapshot(error: &SnapshotError, sticky: Option<&Self>) -> Self {
        let class = match error {
            SnapshotError::Storage(error) => classify(error),
            SnapshotError::ResumeIntent(_)
            | SnapshotError::IntentAfterCommit {
                cause: AdmissionError::Invalid(_),
            } => sticky.map_or(PersistenceClass::Other, |cause| cause.class),
            SnapshotError::IntentAfterCommit { cause } => Self::from_admission(cause).class,
            _ => PersistenceClass::Other,
        };
        Self {
            class,
            text: error.to_string(),
        }
    }

    /// The form that is saved: secrets redacted, no control characters, bounded text.
    pub(crate) fn for_record(&self) -> Self {
        let redactor = secret_guard::SecretRedactor::from_env();
        let mut text: String = secret_guard::redact_text_to_fixed_point(&redactor, &self.text)
            .text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        text.truncate(text.floor_char_boundary(SAVED_TEXT_MAX_BYTES));
        Self {
            class: self.class,
            text,
        }
    }

    /// The only form of a saved cause that may be used as a run's reason.
    pub(crate) fn shown_reason(&self) -> String {
        format!("{SAVED_END_CAUSE_PREFIX}{}", self.text)
    }
}

/// The cause a restored run carries into its later checkpoints: only its own. A run that
/// merely inherits the history (a new run ID) starts without one.
pub(crate) fn inherited(restored: Option<&RestoredState>, run: RunId) -> Option<EndCause> {
    owned_cause(restored?.previous_end_cause.as_ref()?, run)
}

fn owned_cause(saved: &SavedEndCause, run: RunId) -> Option<EndCause> {
    (saved.owner == run.to_string()).then(|| saved.cause.clone())
}

/// The cause is supplementary: a damaged one reads as none and leaves the record usable.
pub(crate) fn lenient<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<EndCause>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    Ok(serde_json::from_value(value)
        .inspect_err(|_| tracing::warn!("saved end cause is unreadable; ignoring it"))
        .ok())
}

/// Real storage failures for tests that run an actual runtime over its database.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    use crate::RunId;

    pub(crate) const CAUSE: &str = "SQLite error: database or disk is full";

    fn execute(db: &Path, sql: &str) {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    /// Makes the writes matched by `event` fail with a real SQLITE_FULL: the trigger inserts
    /// into a table whose rowids are used up.
    pub(crate) fn disk_full_on(db: &Path, event: &str) {
        execute(
            db,
            &format!(
                "CREATE TABLE full_probe(id INTEGER PRIMARY KEY AUTOINCREMENT);
                 INSERT INTO full_probe(id) VALUES(9223372036854775807);
                 CREATE TRIGGER disk_full BEFORE {event}
                 BEGIN INSERT INTO full_probe(id) VALUES(NULL); END;"
            ),
        );
    }

    /// [`disk_full_on`] under its own names, so that several can stand at once.
    pub(crate) fn disk_full_named(db: &Path, name: &str, event: &str) {
        execute(
            db,
            &format!(
                "CREATE TABLE full_{name}(id INTEGER PRIMARY KEY AUTOINCREMENT);
                 INSERT INTO full_{name}(id) VALUES(9223372036854775807);
                 CREATE TRIGGER disk_full_{name} BEFORE {event}
                 BEGIN INSERT INTO full_{name}(id) VALUES(NULL); END;"
            ),
        );
    }

    /// Fails only the intent write that follows the committed terminal snapshot of the runs
    /// matched by `run`, a condition on the intent row. The write that retires the intent
    /// (`active` 0) still succeeds.
    pub(crate) fn fail_terminal_intent(db: &Path, run: &str) {
        disk_full_named(
            db,
            "terminal_intent",
            &format!(
                "UPDATE ON resume_intents
                 WHEN {run}
                   AND json_extract(NEW.payload, '$.active') = 1
                   AND json_extract(NEW.payload, '$.snapshot')
                       IS NOT json_extract(OLD.payload, '$.snapshot')
                   AND (SELECT terminal_phase FROM run_contexts WHERE run_id = NEW.run_id)
                       IN ('Done', 'Error', 'Stopped')"
            ),
        );
    }

    /// Fails the terminal snapshot itself, for the runs matched by `run`, a condition on the
    /// context row. Earlier checkpoints are saved.
    pub(crate) fn fail_terminal_snapshot(db: &Path, run: &str) {
        for (name, write) in [("terminal_insert", "INSERT"), ("terminal_update", "UPDATE")] {
            disk_full_named(
                db,
                name,
                &format!(
                    "{write} ON run_contexts
                     WHEN {run} AND NEW.terminal_phase IN ('Done', 'Error', 'Stopped')"
                ),
            );
        }
    }

    /// The intent write that marks a run as waiting for its model.
    fn model_activity_update(spared: RunId) -> String {
        format!(
            "UPDATE ON resume_intents
             WHEN OLD.run_id <> '{spared}'
               AND json_extract(OLD.payload, '$.wait.activity') IS NOT 'Model'
               AND json_extract(NEW.payload, '$.wait.activity') = 'Model'"
        )
    }

    /// [`disk_full_on`] for that write, for every run but `spared`.
    pub(crate) fn fail_model_activity(db: &Path, spared: RunId) {
        disk_full_on(db, &model_activity_update(spared));
    }

    /// Refuses that write with `message`, a failure that is not a full disk.
    pub(crate) fn abort_model_activity(db: &Path, message: &str) {
        execute(
            db,
            &format!(
                "CREATE TRIGGER refused BEFORE {}
                 BEGIN SELECT RAISE(ABORT, '{message}'); END;",
                model_activity_update(RunId::new(u64::MAX))
            ),
        );
    }

    /// Lets the database be written again after any of the above.
    pub(crate) fn recover(db: &Path) {
        execute(
            db,
            "DROP TRIGGER IF EXISTS disk_full;
             DROP TRIGGER IF EXISTS refused;
             DROP TABLE IF EXISTS full_probe;",
        );
    }
}

#[cfg(test)]
mod tests;
