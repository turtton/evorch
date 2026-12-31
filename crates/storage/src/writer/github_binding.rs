use super::StorageHandle;
use crate::{
    StorageError,
    github_binding::{GithubObserveOutcome, ObservedGithub},
    repo::github_binding as repo,
};

impl StorageHandle {
    /// Commits what one observation of `[github.bindings]` saw: issues generations and
    /// revisions, deletes the rows that do not decode and marks the observed removals.
    ///
    /// Binding metadata is not execution or archive authority, so the job takes no
    /// foreground admission.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails or the writer is closed; nothing is
    /// committed then.
    pub fn github_observe_commit(
        &self,
        observed: ObservedGithub,
    ) -> Result<GithubObserveOutcome, StorageError> {
        self.activity_job(move |conn| repo::observe(conn, &observed))
    }
}
