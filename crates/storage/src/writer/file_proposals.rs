use super::{Command, StorageHandle};
use crate::StorageError;
use crate::file_proposals::{Write, Written};
use std::time::SystemTime;

impl StorageHandle {
    /// A person's decision on a file proposal, or the host's account of applying one. Each
    /// change is one writer transaction; see [`crate::file_proposals`].
    ///
    /// # Errors
    /// Returns an error for SQLite failure or a closed writer.
    pub fn write_file_proposal(
        &self,
        write: Write,
        at: SystemTime,
    ) -> Result<Written, StorageError> {
        let at_ns = crate::system_time_to_ns(at)?;
        self.request(|reply| Command::FileProposal(write, at_ns, reply))
    }
}
