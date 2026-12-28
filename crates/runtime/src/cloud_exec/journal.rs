//! The dispatch journal of the session pool, kept in storage (ADR 0056 §10).

use std::time::SystemTime;

use async_trait::async_trait;
use remote_exec::session::recovery::InterruptionId;
use remote_exec::session::{DispatchEntry, DispatchJournal, JournalError, JournalErrorKind};
use storage::cloud_ledger::{DispatchRefusal, NewCloudDispatch};
use storage::{StorageError, StorageHandle};

#[cfg(test)]
#[path = "journal_tests.rs"]
mod tests;

type Write =
    fn(&StorageHandle, NewCloudDispatch) -> Result<Result<(), DispatchRefusal>, StorageError>;

/// Records the calls of one interruption before the pool sends them.
///
/// `Ok` means the row is committed: it survives the core process, but the latest commits may
/// be lost to a power loss or an operating system crash. A missing row is never proof that a
/// call was not run.
pub struct StoreJournal {
    storage: StorageHandle,
    interruption: InterruptionId,
    write: Write,
}

impl StoreJournal {
    #[must_use]
    pub fn new(storage: StorageHandle, interruption: InterruptionId) -> Self {
        Self {
            storage,
            interruption,
            write: StorageHandle::record_cloud_dispatch,
        }
    }

    #[cfg(test)]
    fn with_write(storage: StorageHandle, interruption: InterruptionId, write: Write) -> Self {
        Self {
            write,
            ..Self::new(storage, interruption)
        }
    }
}

#[async_trait]
impl DispatchJournal for StoreJournal {
    async fn record(&self, entry: &DispatchEntry) -> Result<(), JournalError> {
        let row = NewCloudDispatch {
            record_id: entry.record_id.clone(),
            run_id: entry.run_id.clone(),
            interruption: self.interruption.as_str().to_owned(),
            call_id: entry.call_id.clone(),
            parent_call_id: entry.parent_call_id.clone(),
            tool: entry.tool.clone(),
            env_id: entry.key.env.as_str().to_owned(),
            incarnation: entry.key.incarnation.0,
            at_ns: storage::system_time_to_ns(SystemTime::now()).map_err(failed)?,
        };
        let storage = self.storage.clone();
        let write = self.write;
        // The writer is synchronous. Dropping this future does not stop a write that started.
        match tokio::task::spawn_blocking(move || write(&storage, row)).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(DispatchRefusal::Duplicate))) => Err(JournalError {
                kind: JournalErrorKind::Duplicate,
                detail: "the call is already recorded".into(),
            }),
            Ok(Ok(Err(DispatchRefusal::Invalid(field)))) => {
                Err(failed(format!("{field} is out of bounds")))
            }
            Ok(Err(error)) => Err(failed(error)),
            Err(error) => Err(failed(error)),
        }
    }
}

fn failed(error: impl ToString) -> JournalError {
    JournalError {
        kind: JournalErrorKind::Failed,
        detail: error.to_string(),
    }
}
