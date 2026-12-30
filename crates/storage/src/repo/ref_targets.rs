use rusqlite::{Connection, OptionalExtension};

use crate::StorageError;
use crate::ref_targets::{RefTargetFacts, RefTargetKey, RefTargetMiss};

pub(crate) const ARTIFACT_OWNER_SQL: &str =
    "SELECT thread_id FROM artifact_refs WHERE artifact_id = ?1";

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
        RefTargetKey::LaneReport { lane_id, seq } => {
            let Some(lane) = crate::repo::lanes::get(conn, lane_id)? else {
                return Ok(Err(RefTargetMiss::Absent));
            };
            if !in_scope(conn, owner_thread_id, &lane.thread_id)? {
                return Ok(Err(RefTargetMiss::OutOfScope));
            }
            crate::repo::lanes::report_at(conn, lane_id, *seq)?
                .map(|report| RefTargetFacts::LaneReport {
                    lane_thread_id: lane.thread_id,
                    report: Box::new(report),
                })
                .ok_or(RefTargetMiss::Absent)
        }
        RefTargetKey::PlanTask { task_id } => {
            crate::repo::conversation_plan::plan_node(conn, owner_thread_id, task_id)?
                .map(|(title, status)| RefTargetFacts::PlanTask { title, status })
                .ok_or(RefTargetMiss::Absent)
        }
        RefTargetKey::Run { run_id } => {
            let Some(thread_id) = crate::repo::threads::resolve_thread_id(conn, run_id)? else {
                return Ok(Err(RefTargetMiss::Absent));
            };
            if in_scope(conn, owner_thread_id, &thread_id)? {
                Ok(RefTargetFacts::Run { thread_id })
            } else {
                Err(RefTargetMiss::OutOfScope)
            }
        }
        RefTargetKey::Reminder { id } => crate::repo::reminders::get(conn, owner_thread_id, id)?
            .map(|reminder| RefTargetFacts::Reminder {
                due_at_ns: reminder.due_at_ns,
                body: reminder.body,
            })
            .ok_or(RefTargetMiss::Absent),
    })
}

/// Whether `thread_id` is `asking_thread_id` itself or a live lane it manages.
pub(crate) fn in_scope(
    conn: &Connection,
    asking_thread_id: &str,
    thread_id: &str,
) -> Result<bool, StorageError> {
    if thread_id == asking_thread_id {
        return Ok(true);
    }
    let Some(lane) = crate::repo::lanes::get_by_thread(conn, thread_id)? else {
        return Ok(false);
    };
    Ok(lane.lead_thread_id.as_deref() == Some(asking_thread_id)
        && lane.policy.is_managed()
        && crate::repo::threads::get(conn, thread_id)?.is_some())
}

/// The thread within `asking_thread_id`'s scope that holds the artifact.
pub(crate) fn artifact_owner(
    conn: &Connection,
    asking_thread_id: &str,
    artifact_id: &str,
) -> Result<Option<String>, StorageError> {
    let owner: Option<Option<String>> = conn
        .query_row(ARTIFACT_OWNER_SQL, [artifact_id], |row| row.get(0))
        .optional()?;
    let Some(owner) = owner.flatten() else {
        return Ok(None);
    };
    Ok(in_scope(conn, asking_thread_id, &owner)?.then_some(owner))
}

#[cfg(test)]
mod tests;
