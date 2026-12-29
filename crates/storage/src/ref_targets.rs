//! Whether a thread owns what a reference names: its artifact, or its link to a pull request.
use crate::artifact_refs::ArtifactRef;
use crate::pull_requests::{PullRequestKey, PullRequestLink};
use crate::threads::ThreadRow;
use crate::{Database, StorageError};

/// What a reference names, within the thread that claims it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefTargetKey {
    Artifact { artifact_id: String },
    PullRequest { key: PullRequestKey },
}

/// What the database holds for a target its owner has. The owner is a live thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefTargetFacts {
    /// The artifact index row is the owner's. The file it describes is not read here.
    Artifact {
        owner: Box<ThreadRow>,
        indexed: ArtifactRef,
    },
    /// The owner's active link to the pull request.
    PullRequest { link: PullRequestLink },
}

/// Why the owner has no such target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefTargetMiss {
    /// The thread is not stored, or retention deleted it.
    OwnerGone,
    NotIndexed,
    NotLinked,
}

impl Database {
    /// Looks up what `owner_thread_id` holds for `target`. Reads no file and begins no
    /// transaction, so it may run inside a read snapshot.
    ///
    /// # Errors
    /// SQLite access or row decoding fails, or a pull request key is invalid.
    pub fn ref_target(
        &self,
        owner_thread_id: &str,
        target: &RefTargetKey,
    ) -> Result<Result<RefTargetFacts, RefTargetMiss>, StorageError> {
        crate::repo::ref_targets::check(&self.conn, owner_thread_id, target)
    }
}
