//! The record of how a conversation root began (migration v119).
//!
//! It is written in the transaction that accepts the root's first input, before the run is
//! published. It is not proof that the run was published, that it is the thread's current root,
//! that it finished, or that it holds any authority.

use crate::{Database, StorageError};

/// A new conversation root of a thread, and whether it began as an intake conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRootStart {
    pub run_id: String,
    pub thread_id: String,
    /// The intake generation in its text form when the root began as a Discord intake
    /// conversation; `None` for an ordinary conversation.
    pub intake_generation: Option<String>,
    pub created_at_ns: i64,
}

impl ThreadRootStart {
    #[must_use]
    pub fn is_intake(&self) -> bool {
        self.intake_generation.is_some()
    }
}

impl Database {
    /// The roots recorded for `thread_id`, in the order they were recorded.
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn thread_root_starts(
        &self,
        thread_id: &str,
    ) -> Result<Vec<ThreadRootStart>, StorageError> {
        crate::repo::thread_root_starts::starts_of(&self.conn, thread_id)
    }

    /// The record of the root run `run_id`, if one was written.
    ///
    /// # Errors
    /// Returns an error if SQLite access or row decoding fails.
    pub fn thread_root_start(&self, run_id: &str) -> Result<Option<ThreadRootStart>, StorageError> {
        crate::repo::thread_root_starts::start_of(&self.conn, run_id)
    }

    /// The runs recorded as new roots of each of `thread_ids`, in no particular order. A row
    /// that does not decode is left out and counted. A thread without a record has no entry.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn thread_root_starts_of_lenient(
        &self,
        thread_ids: &[String],
    ) -> Result<crate::lenient::Lenient<std::collections::HashMap<String, Vec<String>>>, StorageError>
    {
        crate::repo::thread_root_starts::starts_of_threads_lenient(&self.conn, thread_ids)
    }
}
