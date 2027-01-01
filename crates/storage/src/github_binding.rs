//! The persistent state of the GitHub intake bindings (migration v131).
//!
//! The host observes `[github.bindings]` and commits what it saw with
//! [`StorageHandle::github_observe_commit`](crate::StorageHandle::github_observe_commit);
//! storage issues every generation and revision, so a value is never issued twice. A row
//! keeps a binding's identity. It does not say that the binding is enabled or may act now:
//! only the file says that.

use crate::github_notice::GithubRowDiagnostic;
use crate::repo::github_binding as repo;
use crate::{Database, StorageError};

/// One stored binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubBindingRow {
    /// The name under `[github.bindings.<name>]`.
    pub binding_key: String,
    /// The project root as written in the file.
    pub project_root: String,
    pub intake_thread: Option<String>,
    /// The identity of the intake: another project root or thread is another generation.
    pub generation: u64,
    /// Moves whenever the observed configuration of the binding changes, including its
    /// removal and its return.
    pub config_revision: u64,
    /// The digest of the observed configuration, `closed` or `removed`.
    pub config_fp: String,
    /// The owner's removal of the binding was observed.
    pub removed: bool,
}

/// What a binding is bound to, as written in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubBindingIdentity {
    pub project_root: String,
    pub intake_thread: Option<String>,
}

/// One binding the file lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedBinding {
    pub binding_key: String,
    /// `None` for a binding that cannot be used: a stored identity is kept.
    pub identity: Option<GithubBindingIdentity>,
    /// The repositories of a usable binding. `None` for one that cannot be used: nothing
    /// read for it is dropped.
    pub repos: Option<Vec<String>>,
    /// The conversation its candidates go to; `None` for no lead or for the intake itself.
    pub lead: Option<String>,
    pub config_fp: String,
}

/// What one observation of the file saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedGithub {
    /// The names of all bindings could be listed, so a stored binding that is not listed was
    /// removed. Without it nothing is removed.
    pub enumerable: bool,
    pub bindings: Vec<ObservedBinding>,
}

/// What an observation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubObserveOutcome {
    Committed {
        /// Every stored binding after the commit, removed ones included, by key.
        rows: Vec<GithubBindingRow>,
        /// The rows that did not decode and were deleted: their key, where it can be read.
        quarantined: Vec<Option<String>>,
        /// Something was written.
        changed: bool,
        /// The candidate route rows that had to be replaced.
        diagnostics: Vec<GithubRowDiagnostic>,
    },
    /// The counters do not decode, so no value can be issued: nothing was written.
    StateUnreadable,
}

/// The state of a binding some work was started under. The work may commit only while the
/// binding is still in that state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubExpect {
    pub binding_key: String,
    pub generation: u64,
    pub config_revision: u64,
}

impl Database {
    /// The stored state of one binding.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails or the row does not decode.
    pub fn github_binding_row(&self, key: &str) -> Result<Option<GithubBindingRow>, StorageError> {
        repo::row_of(&self.conn, key)
    }

    /// Whether a stored binding that was not removed names `thread` as its intake thread.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails or any row of this thread does not decode. A
    /// damaged row of another thread is not read.
    pub fn github_thread_bound(&self, thread: &str) -> Result<bool, StorageError> {
        repo::thread_bound(&self.conn, thread)
    }

    /// Whether the binding is stored, not removed and still in the expected state. A row
    /// that does not decode is not current.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn github_binding_current(&self, expect: &GithubExpect) -> Result<bool, StorageError> {
        repo::expect_current(&self.conn, expect)
    }
}
