use rusqlite::Connection;

use crate::StorageError;
use crate::ref_targets::{RefTargetFacts, RefTargetKey, RefTargetMiss};

/// Reads only through `conn` and begins nothing, so a caller's read snapshot or write
/// transaction covers it.
pub(crate) fn check(
    conn: &Connection,
    owner_thread_id: &str,
    target: &RefTargetKey,
) -> Result<Result<RefTargetFacts, RefTargetMiss>, StorageError> {
    let Some(owner) = crate::repo::threads::get(conn, owner_thread_id)? else {
        return Ok(Err(RefTargetMiss::OwnerGone));
    };
    Ok(match target {
        RefTargetKey::Artifact { artifact_id } => {
            crate::repo::artifact_refs::ref_for_thread(conn, owner_thread_id, artifact_id)?
                .map(|indexed| RefTargetFacts::Artifact {
                    owner: Box::new(owner),
                    indexed,
                })
                .ok_or(RefTargetMiss::NotIndexed)
        }
        RefTargetKey::PullRequest { key } => {
            crate::repo::pull_requests::active_link_for_key(conn, owner_thread_id, key)?
                .map(|link| RefTargetFacts::PullRequest { link })
                .ok_or(RefTargetMiss::NotLinked)
        }
    })
}

#[cfg(test)]
mod tests;
