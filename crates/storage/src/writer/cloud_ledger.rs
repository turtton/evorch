//! The cloud lane records through the single writer (ADR 0056), and the one read of them that
//! does not go through it.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use super::StorageHandle;
use crate::StorageError;
use crate::cloud_ledger::{
    CloudBindingRead, CloudDispatchRead, CloudIncarnationState, CloudOwnership, CloudRestore,
    DestroyOutcomeRefusal, DestroyOutcomeTag, DestroyRecord, DestroyRefusal, DispatchRefusal,
    EnvEnd, EnvEndRefusal, EnvUse, EnvUseRead, EnvUseRefusal, Epoch, Incarnation,
    IncarnationRefusal, LedgerCorrupt, NewCloudDestroy, NewCloudDispatch, NewCloudStart, NewEnvEnd,
    NewEnvUse, OutcomeRefusal, RestoreMark, RestoreTimeUnreadable, StartKey, StartOutcomeTag,
    StartRecord, StartRefusal, StartState, ThreadCloudIncarnations, WaiverProvenance, WaiverRecord,
    WaiverRefusal, WaiverTarget, WakeAbsentRefusal,
};
use crate::repo::{cloud_dispatch, cloud_environments, cloud_ledger};

impl StorageHandle {
    /// Opens the next restore epoch and returns every cloud ledger row as of that moment.
    /// Records of earlier epochs are not changed.
    ///
    /// # Errors
    /// An SQL failure or a closed writer. A row that does not decode is not an error.
    pub fn begin_cloud_restore(
        &self,
        at_ns: i64,
    ) -> Result<Result<CloudRestore, LedgerCorrupt>, StorageError> {
        self.lane_job(true, move |conn| cloud_ledger::begin_restore(conn, at_ns))
    }

    /// The first restore after `epoch`, or `None` when there was none since.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn first_cloud_restore_after(
        &self,
        epoch: Epoch,
    ) -> Result<Result<Option<RestoreMark>, RestoreTimeUnreadable>, StorageError> {
        self.lane_job(false, move |conn| {
            cloud_ledger::first_restore_after(conn, epoch)
        })
    }

    /// Records incarnation 1 of a bound lane; a retry with the same name returns it.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn record_first_cloud_incarnation(
        &self,
        thread_id: String,
        env_name: String,
        epoch: Epoch,
        at_ns: i64,
    ) -> Result<Result<Incarnation, IncarnationRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::record_first_incarnation(conn, &thread_id, &env_name, epoch, at_ns)
        })
    }

    /// Records a create, fork or wake. Send it only after this returned a record. Every call
    /// is a new operation.
    ///
    /// # Errors
    /// An SQL failure, a failure of the random source or a closed writer.
    pub fn record_cloud_start(
        &self,
        start: NewCloudStart,
    ) -> Result<Result<StartRecord, StartRefusal>, StorageError> {
        self.lane_job(true, move |conn| cloud_ledger::record_start(conn, &start))
    }

    /// Appends what became of a recorded start.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn record_cloud_start_outcome(
        &self,
        key: StartKey,
        outcome: StartOutcomeTag,
        at_ns: i64,
    ) -> Result<Result<StartState, OutcomeRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::record_outcome(conn, &key, outcome, at_ns)
        })
    }

    /// Records a human's waiver of a start whose outcome is unknown.
    ///
    /// # Errors
    /// An SQL failure, a `client_id` outside 1 to 256 characters, a failure of the random
    /// source or a closed writer.
    pub fn record_cloud_waiver(
        &self,
        target: WaiverTarget,
        by: WaiverProvenance,
        at_ns: i64,
    ) -> Result<Result<WaiverRecord, WaiverRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::record_waiver(conn, &target, &by, at_ns)
        })
    }

    /// Records a destroy. Send it only after this returned a record.
    ///
    /// # Errors
    /// An SQL failure, a `client_id` outside 1 to 256 characters, a failure of the random
    /// source or a closed writer.
    pub fn record_cloud_destroy(
        &self,
        destroy: NewCloudDestroy,
    ) -> Result<Result<DestroyRecord, DestroyRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::destroy::record_destroy(conn, &destroy)
        })
    }

    /// Appends what became of a recorded destroy. Pass
    /// [`DestroyOutcomeTag::Confirmed`] only for a verified absence.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn record_cloud_destroy_outcome(
        &self,
        op_id: u64,
        outcome: DestroyOutcomeTag,
        at_ns: i64,
    ) -> Result<Result<DestroyOutcomeTag, DestroyOutcomeRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::destroy::record_destroy_outcome(conn, op_id, outcome, at_ns)
        })
    }

    /// Records that a lane no longer owns the environment of an incarnation.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn record_cloud_env_end(
        &self,
        end: NewEnvEnd,
    ) -> Result<Result<EnvEnd, EnvEndRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::destroy::record_env_end(conn, &end)
        })
    }

    /// Records a wake that found no environment: the no-effect outcome of the start and the
    /// end of the ownership, both or neither.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn record_cloud_wake_absent(
        &self,
        key: StartKey,
        epoch: Epoch,
        at_ns: i64,
    ) -> Result<Result<EnvEnd, WakeAbsentRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::destroy::record_wake_absent(conn, &key, epoch, at_ns)
        })
    }

    /// Saves the last use and the current hold of an incarnation in its one use record. The
    /// stored time never moves back. The commit is durable before this returns.
    ///
    /// # Errors
    /// An SQL failure, a hold that could not be read again or a closed writer.
    pub fn record_cloud_env_use(
        &self,
        new: NewEnvUse,
    ) -> Result<Result<EnvUse, EnvUseRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::uses::record_env_use(conn, &new)
        })
    }

    /// Every use record, each decoded on its own.
    ///
    /// # Errors
    /// An SQL failure or a closed writer. A row that does not decode is not an error.
    pub fn cloud_env_uses(&self) -> Result<Vec<EnvUseRead>, StorageError> {
        self.lane_job(false, cloud_ledger::uses::all_env_uses)
    }

    /// The destroy and end records and the names of the ledger, as of one moment.
    ///
    /// # Errors
    /// An SQL failure or a closed writer. A row that does not decode is not an error.
    pub fn cloud_ownership(&self) -> Result<CloudOwnership, StorageError> {
        self.lane_job(false, cloud_ledger::destroy::ownership)
    }

    /// What the binding ledger holds for a thread; `None` means the thread is local.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn cloud_binding(
        &self,
        thread_id: String,
    ) -> Result<Option<CloudBindingRead>, StorageError> {
        self.lane_job(false, move |conn| {
            cloud_environments::binding_for_thread(conn, &thread_id)
        })
    }

    /// Every binding, each decoded on its own.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn cloud_bindings(&self) -> Result<Vec<CloudBindingRead>, StorageError> {
        self.lane_job(false, cloud_environments::all_bindings)
    }

    /// The state of one incarnation. It blocks on the writer thread.
    ///
    /// # Errors
    /// An SQL failure or a closed writer. A row that does not decode is not an error.
    pub fn cloud_incarnation_state(
        &self,
        thread_id: String,
        incarnation: u32,
    ) -> Result<CloudIncarnationState, StorageError> {
        self.lane_job(false, move |conn| {
            cloud_ledger::state::incarnation_state(conn, &thread_id, incarnation)
        })
    }

    /// The states of the incarnations of one thread. It blocks on the writer thread;
    /// [`read_cloud_thread_incarnations`](Self::read_cloud_thread_incarnations) does not.
    ///
    /// # Errors
    /// An SQL failure or a closed writer. A row that does not decode is not an error.
    pub fn cloud_thread_incarnations(
        &self,
        thread_id: String,
    ) -> Result<ThreadCloudIncarnations, StorageError> {
        self.lane_job(false, move |conn| {
            cloud_ledger::state::thread_incarnations(conn, &thread_id)
        })
    }

    /// The states of the incarnations of one thread as last committed, derived as
    /// [`cloud_thread_incarnations`](Self::cloud_thread_incarnations) derives them, on a
    /// read-only connection opened for this call. It waits neither for the writer thread to
    /// finish its work, nor for the writer's queue, nor for an async task, so a restore may
    /// call it under its gates.
    ///
    /// # Errors
    /// The database cannot be opened or read, a lock that a read needs is held by another
    /// connection (it is not waited for), or an SQL failure. A row that does not decode is not
    /// an error.
    pub fn read_cloud_thread_incarnations(
        &self,
        thread_id: &str,
    ) -> Result<ThreadCloudIncarnations, StorageError> {
        let conn = read_now(&self.2.db_path)?;
        cloud_ledger::state::thread_incarnations(&conn, thread_id)
    }

    /// Binds a lane thread to a cloud environment, which no product path does yet.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    #[cfg(feature = "test-support")]
    pub fn bind_cloud_for_test(
        &self,
        thread_id: String,
        lane_id: String,
        provider: crate::cloud_ledger::ProviderTag,
        project_key: String,
        at_ns: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::bind_for_test(conn, &thread_id, &lane_id, provider, &project_key, at_ns)
        })
    }

    /// Records a remote tool call. `Ok` only after the commit, so send the call only then.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn record_cloud_dispatch(
        &self,
        new: NewCloudDispatch,
    ) -> Result<Result<(), DispatchRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_dispatch::record_dispatch(conn, &new)
        })
    }

    /// Every recorded call of a run.
    ///
    /// # Errors
    /// An SQL failure or a closed writer. A row that does not decode is not an error.
    pub fn cloud_dispatches_of_run(
        &self,
        run_id: String,
    ) -> Result<Vec<CloudDispatchRead>, StorageError> {
        self.lane_job(false, move |conn| {
            cloud_dispatch::dispatches_of_run(conn, &run_id)
        })
    }
}

/// A read-only connection with no busy timeout; rusqlite sets one of 5 s on open.
fn read_now(path: &Path) -> Result<Connection, StorageError> {
    let conn = Connection::open_with_flags(
        crate::db::checked_db_path(path)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::ZERO)?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::read_now;
    use crate::Storage;
    use crate::repo::cloud_environments::tests::Fixture;

    // T4
    // Given: a database whose writer is closed
    // When: another connection holds SQLite's exclusive lock
    // Then: the read, which has no busy timeout, is an error rather than a wait
    #[test]
    fn a_read_of_a_locked_database_is_an_error_at_once() {
        let f = Fixture::new();
        let storage = Storage::open(f.config.clone()).unwrap();
        let handle = storage.handle();
        storage.close();
        let timeout: i64 = read_now(&f.config.db_path)
            .unwrap()
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(timeout, 0);
        handle.read_cloud_thread_incarnations("thread-1").unwrap();

        // A plain BEGIN EXCLUSIVE does not keep a reader out of a WAL database.
        let holder = Connection::open(&f.config.db_path).unwrap();
        holder
            .pragma_update(None, "locking_mode", "EXCLUSIVE")
            .unwrap();
        holder.execute_batch("BEGIN EXCLUSIVE; COMMIT;").unwrap();
        let error = handle
            .read_cloud_thread_incarnations("thread-1")
            .expect_err("the database is locked")
            .to_string();
        assert!(error.contains("locked"), "{error}");
    }
}
