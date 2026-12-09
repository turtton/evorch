//! The reads behind the runtime's plan reminder (see `crate::conversation_plan::reminder`).

use event_bus::PlanTaskStatus;
use rusqlite::{Connection, OptionalExtension, params};

use super::{ensure_live_thread, read_tx, to_u64};
use crate::StorageError;
use crate::conversation_plan::{
    PlanLeafFollow, PlanLinkKind, PlanOpenLeaf, PlanReminderDetail, PlanReminderRead,
    lane_of_link_source, lane_plan_terminal,
};

/// The plan marker of `thread_id` in one read transaction; with `detail`, also its open leaves
/// and what follows each (for `IfCurrent`, only when the plan read here is the one named). A thread without a plan reads as revision 0 with no tasks.
pub(crate) fn reminder_read(
    conn: &Connection,
    thread_id: &str,
    detail: &PlanReminderDetail,
) -> Result<PlanReminderRead, StorageError> {
    let tx = read_tx(conn)?;
    ensure_live_thread(&tx, thread_id)?;
    let row = tx
        .query_row(
            "SELECT plan_id, revision, node_count, plan_bytes FROM conversation_plans \
             WHERE thread_id = ?1",
            [thread_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((plan_id, revision, node_count, plan_bytes)) = row else {
        return Ok(PlanReminderRead {
            plan_id: None,
            revision: 0,
            node_count: 0,
            plan_bytes: 0,
            open_leaves: matches!(detail, PlanReminderDetail::Always).then(Vec::new),
        });
    };
    let wanted = match detail {
        PlanReminderDetail::Marker => false,
        PlanReminderDetail::Always => true,
        PlanReminderDetail::IfCurrent {
            plan_id: named,
            revision: at,
        } => *named == plan_id && *at == to_u64(revision, "plan revision")?,
    };
    let open_leaves = if wanted {
        Some(open_leaves(&tx, &plan_id)?)
    } else {
        None
    };
    Ok(PlanReminderRead {
        revision: to_u64(revision, "plan revision")?,
        node_count: u32::try_from(node_count)
            .map_err(|_| StorageError::OutOfRange("plan node count"))?,
        plan_bytes: to_u64(plan_bytes, "plan bytes")?,
        plan_id: Some(plan_id),
        open_leaves,
    })
}

fn open_leaves(conn: &Connection, plan_id: &str) -> Result<Vec<PlanOpenLeaf>, StorageError> {
    let mut statement = conn.prepare_cached(
        "SELECT n.task_id, l.source_kind, l.source_id, l.owner_thread_id, l.generation \
         FROM conversation_plan_nodes n \
         LEFT JOIN conversation_plan_links l ON l.plan_id = n.plan_id \
           AND l.task_id = n.task_id AND l.state = 'active' \
         WHERE n.plan_id = ?1 AND n.child_count = 0 \
           AND (n.status IS NULL OR n.status <> ?2) ORDER BY n.ord",
    )?;
    let rows = statement
        .query_map(
            params![plan_id, PlanTaskStatus::Completed.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(task_id, kind, source_id, owner, generation)| {
            let follow = match (kind.as_deref().and_then(PlanLinkKind::parse), source_id) {
                (Some(PlanLinkKind::Delegate), Some(source_id)) => {
                    PlanLeafFollow::Delegate { source_id }
                }
                (Some(PlanLinkKind::Lane), Some(source_id)) => PlanLeafFollow::Lane {
                    terminal: lane_terminal(
                        conn,
                        &source_id,
                        owner.as_deref().unwrap_or_default(),
                        u64::try_from(generation.unwrap_or(0)).unwrap_or(0),
                    ),
                },
                _ => PlanLeafFollow::Manual,
            };
            Ok(PlanOpenLeaf { task_id, follow })
        })
        .collect()
}

/// [`lane_plan_terminal`] of the lane a link follows, read as `sync_lane` reads the ledger. A
/// lane whose management does not match the link (or that cannot be read) is not terminal.
fn lane_terminal(conn: &Connection, source_id: &str, owner: &str, generation: u64) -> bool {
    let read = || -> Result<bool, StorageError> {
        let Some(lane_id) = lane_of_link_source(source_id) else {
            return Ok(false);
        };
        let Some(lane) = crate::repo::lanes::get(conn, lane_id)? else {
            return Ok(false);
        };
        let ended = !lane.policy.is_managed()
            || lane.lead_thread_id.as_deref() != Some(owner)
            || crate::repo::lanes::relation_epoch(conn, &lane.lane_id)? != generation;
        if ended {
            return Ok(false);
        }
        let report = crate::repo::lanes::current_report(conn, &lane)?;
        let close =
            crate::repo::lane_control::current_close(conn, &lane.lane_id)?.map(|close| close.kind);
        Ok(lane_plan_terminal(
            &lane,
            report.as_ref(),
            close,
            crate::repo::lanes::lane_root_ended(conn, &lane)?,
        ))
    };
    read().unwrap_or(false)
}
