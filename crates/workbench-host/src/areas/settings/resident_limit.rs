//! Setting the core-wide limit on resident Claude Agent SDK sessions: the file is written and the
//! models are reloaded in one operation, so the running core follows the saved value at once.
use workbench_protocol::namespaces::settings::{SaveResidentSessionLimit, SettingsRevision};

use super::{Done, Failure, Inner, lock, store::SaveError};

impl Inner {
    /// Writes the limit, then reloads. The writer is held from the write to the end of the
    /// reload, so no other save of this core lands between them. The reload applies the whole
    /// saved file, other saved changes included. A failure carries the written revision only
    /// when this operation wrote the file.
    pub(super) async fn save_resident_session_limit(
        &self,
        save: SaveResidentSessionLimit,
    ) -> Result<Done, (Failure, Option<SettingsRevision>)> {
        let _writer = self.writer.lock().await;
        let store = self.store.clone();
        let expected = save.expected_revision.clone();
        let limit = save.max_resident_sessions;
        let written = Self::blocking(move || store.save_resident_session_limit(&expected, limit))
            .await
            .map_err(|failure| (failure, None))?
            .map_err(|error| (Failure::from(error), None))?;
        let wrote = written != save.expected_revision;
        let written_if_wrote = || wrote.then(|| written.clone());

        if let Err(failure) = self.reread().await {
            if wrote {
                self.set_applied(None, Some(failure.message.clone()));
            }
            return Err((failure, written_if_wrote()));
        }
        if lock(&self.state).snapshot.revision != written {
            // Another process changed the file between the write and the read.
            let failure = Failure::from(SaveError::Stale);
            if wrote {
                self.set_applied(None, Some(failure.message.clone()));
            }
            return Err((failure, written_if_wrote()));
        }
        // A matching applied revision does not prove the running value: an earlier applied
        // file can have the same bytes, and other reload paths do not update it. Only a save
        // that wrote nothing, of a file that is applied and a value the core already uses,
        // needs no reload.
        let applied = lock(&self.state).snapshot.applied_revision.as_ref() == Some(&written);
        let running_matches = self
            .features
            .resident_session_limit()
            .is_none_or(|running| running == limit);
        if !wrote && applied && running_matches {
            return Ok(Done {
                revision: Some(written),
                message: None,
            });
        }
        let revision = written.clone();
        self.reload_revision(revision)
            .await
            .map_err(|failure| (failure, written_if_wrote()))
    }
}
