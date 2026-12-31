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
    /// `None` for an ordinary conversation. A GitHub intake conversation records `github:`
    /// and its generation; a Discord one records its generation alone.
    pub intake_generation: Option<String>,
    pub created_at_ns: i64,
}

/// How a conversation root began, as its start record says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartKind {
    Ordinary,
    DiscordIntake,
    GithubIntake,
}

impl ThreadRootStart {
    #[must_use]
    pub fn kind(&self) -> StartKind {
        match &self.intake_generation {
            None => StartKind::Ordinary,
            Some(text) if text.starts_with("github:") => StartKind::GithubIntake,
            Some(_) => StartKind::DiscordIntake,
        }
    }

    /// Whether the root began as an intake conversation of any service.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_kind_from_text() {
        let kind = |text: Option<&str>| {
            let start = ThreadRootStart {
                run_id: "run".into(),
                thread_id: "thread".into(),
                intake_generation: text.map(str::to_owned),
                created_at_ns: 0,
            };
            (start.kind(), start.is_intake())
        };
        assert_eq!(kind(None), (StartKind::Ordinary, false));
        assert_eq!(kind(Some("github:3")), (StartKind::GithubIntake, true));
        // Every other text an earlier build wrote is a Discord generation.
        for text in ["i0000000000000007-1", "7"] {
            assert_eq!(kind(Some(text)), (StartKind::DiscordIntake, true));
        }
    }
}
