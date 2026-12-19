//! Host sidebar projection fences. The file is saved before mirror/ACK; a failed
//! CAS leaves the durable management record pending for repair, never deletion.
use crate::{
    StorageError,
    lanes::LaneRecord,
    lenient::{Lenient, Skipped},
    threads::{ThreadUpsert, ThreadWriter},
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SidebarMembershipFence {
    pub topology_revision: u64,
    pub management_revisions: Vec<(String, u64)>,
    pub closes: Vec<CloseProjection>,
}

/// The exact lane state against which a saved projection can be mirrored or ACKed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseProjection {
    pub lane_id: String,
    pub thread_id: String,
    pub current_close_id: Option<String>,
    pub archive_at_ns: Option<i64>,
    pub request_revision: u64,
    pub management_revision: u64,
}

#[derive(Debug, Clone)]
pub struct SidebarProjectionSnapshot {
    pub fence: SidebarMembershipFence,
    pub lanes: Vec<LaneRecord>,
    pub projection_pending: bool,
    pub revision_floors: BTreeMap<String, (u64, u64)>,
}

impl crate::StorageHandle {
    /// Capture authoritative membership. File repair calls this under the shared
    /// sidebar lock; a later mirror rechecks it with a CAS. No state is ACKed here.
    pub fn sidebar_projection_snapshot(
        &self,
        thread_ids: Vec<String>,
    ) -> Result<SidebarProjectionSnapshot, StorageError> {
        self.lane_job(false, move |conn| {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
            let snapshot = membership_snapshot(&tx, thread_ids)?;
            tx.commit()?;
            Ok(snapshot)
        })
    }

    /// The live lanes whose thread is not in `listed`, with the thread row the lane's
    /// thread has (a runtime lane is created in the ledger only, so the sidebar file never
    /// listed it). One short read; no state is ACKed.
    pub fn unlisted_lane_threads(
        &self,
        listed: Vec<String>,
    ) -> Result<Vec<(LaneRecord, Option<crate::threads::ThreadRow>)>, StorageError> {
        self.lane_job(false, move |conn| unlisted_lane_threads(conn, listed))
    }

    /// Mirror only a file checked against this exact membership, then ACK the
    /// revisions it durably contains. Checks, mirror and ACK share one transaction.
    pub fn project_sidebar_threads(
        &self,
        threads: Vec<ThreadUpsert>,
        fence: SidebarMembershipFence,
        acknowledge: bool,
    ) -> Result<usize, StorageError> {
        self.project_sidebar(threads, fence, acknowledge, None)
    }

    pub fn project_sidebar_close(
        &self,
        threads: Vec<ThreadUpsert>,
        fence: SidebarMembershipFence,
        lane: String,
    ) -> Result<usize, StorageError> {
        self.project_sidebar(threads, fence, true, Some(lane))
    }

    fn project_sidebar(
        &self,
        threads: Vec<ThreadUpsert>,
        fence: SidebarMembershipFence,
        acknowledge: bool,
        close_ack: Option<String>,
    ) -> Result<usize, StorageError> {
        self.thread_ledger_job(move |conn| {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            if crate::repo::lane_management::topology_revision(&tx)? != fence.topology_revision {
                return Err(StorageError::LaneManagement(
                    crate::lane_management::LaneManagementError::StaleManagementRevision,
                ));
            }
            for (id, revision) in &fence.management_revisions {
                let lane =
                    crate::repo::lanes::get(&tx, id)?.ok_or(StorageError::LaneManagement(
                        crate::lane_management::LaneManagementError::StaleManagementRevision,
                    ))?;
                if lane.management_revision != *revision {
                    return Err(StorageError::LaneManagement(
                        crate::lane_management::LaneManagementError::StaleManagementRevision,
                    ));
                }
            }
            // Compare pointer and request revision too: clearing and reclosing must
            // not ACK a file saved for the superseded reason.
            for close in &fence.closes {
                if close_projection(&tx, &close.lane_id)?.as_ref() != Some(close) {
                    return Err(stale());
                }
            }
            let skipped = crate::repo::threads::upsert_in(&tx, ThreadWriter::Host, &threads)?;
            if let Some(id) = close_ack {
                let close = fence.closes.iter().find(|close| close.lane_id == id).ok_or_else(stale)?;
                if skipped != 0 || !threads.iter().any(|thread| thread.thread_id == close.thread_id) {
                    return Err(stale());
                }
                tx.execute("UPDATE lanes SET close_projection_pending=0 WHERE lane_id=?1 AND close_projection_pending=1", [&close.lane_id])?;
            }
            if acknowledge {
                for (id, revision) in &fence.management_revisions {
                    crate::repo::lane_management::ack_projection(&tx, id, *revision)?;
                }
            }
            tx.commit()?;
            Ok(skipped)
        })
    }
}

impl crate::Database {
    /// Like [`crate::StorageHandle::unlisted_lane_threads`], omitting unlisted
    /// lanes whose lane or thread row no longer decodes.
    pub fn unlisted_lane_threads_lenient(
        &self,
        listed: Vec<String>,
    ) -> Result<Lenient<Vec<UnlistedLane>>, StorageError> {
        let listed: std::collections::BTreeSet<_> = listed.into_iter().collect();
        let mut unlisted = Vec::new();
        let mut skipped = Skipped::default();
        for id in crate::repo::lanes::live_thread_ids(&self.conn)? {
            if listed.contains(&id) {
                continue;
            }
            let Some(Some(lane)) =
                skipped.row(crate::repo::lanes::get_by_thread(&self.conn, &id))?
            else {
                continue;
            };
            if let Some(row) = skipped.row(crate::repo::threads::get(&self.conn, &id))? {
                unlisted.push((lane, row));
            }
        }
        Ok(skipped.finish(unlisted))
    }

    /// One short, consistent observation of the live lane links on a saved
    /// sidebar path. No read transaction spans a filesystem operation.
    pub fn close_path_projection(
        &self,
        lanes: &[&str],
        thread: &str,
    ) -> Result<Vec<CloseProjection>, StorageError> {
        let ids =
            serde_json::to_string(lanes).map_err(|e| StorageError::Serialization(e.to_string()))?;
        let mut query = self.conn.prepare_cached(&format!(
            "{CLOSE_SELECT} WHERE l.lane_id IN (SELECT value FROM json_each(?1)) AND {LIVE}
              AND NOT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id=?2)"
        ))?;
        Ok(query
            .query_map(rusqlite::params![ids, thread], decode_close)?
            .collect::<Result<_, _>>()?)
    }

    pub fn close_projection(&self, lane: &str) -> Result<Option<CloseProjection>, StorageError> {
        close_projection(&self.conn, lane)
    }

    /// The first lane (oldest explicit close, then lane id) whose closed-lane grace ended at
    /// `cutoff_ns`. A read; it archives nothing.
    pub fn due_lane_close(&self, cutoff_ns: i64) -> Result<Option<String>, StorageError> {
        Ok(self
            .conn
            .prepare_cached(DUE_LANE_CLOSE)?
            .query_row([cutoff_ns], |row| row.get(0))
            .optional()?)
    }

    pub fn pending_close_projection_after(
        &self,
        after: Option<&str>,
    ) -> Result<Option<String>, StorageError> {
        Ok(self.conn.query_row(
            "SELECT lane_id FROM lanes WHERE close_projection_pending=1 AND lane_id>COALESCE(?1,'')
              AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones) ORDER BY lane_id LIMIT 1",
            [after], |r| r.get(0),
        ).optional()?)
    }

    /// Whether any lane-management change is committed but not yet ACKed by a
    /// saved sidebar repair: the same condition that holds online deletion.
    /// One short autocommit read; do not call it inside a read transaction.
    pub fn management_projection_pending(&self) -> Result<bool, StorageError> {
        debug_assert!(self.conn.is_autocommit());
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM lanes INDEXED BY lane_management_projection_pending WHERE management_revision>1 AND management_projection_revision<management_revision)",
            [],
            |row| row.get(0),
        )?)
    }

    /// Read-only observation; callers fence concurrent ledger writes. Do not
    /// keep a read transaction open across a whole sidebar or across file I/O.
    pub fn sidebar_projection_snapshot(
        &self,
        thread_ids: Vec<String>,
    ) -> Result<SidebarProjectionSnapshot, StorageError> {
        membership_snapshot(&self.conn, thread_ids)
    }
}

type UnlistedLane = (LaneRecord, Option<crate::threads::ThreadRow>);

fn unlisted_lane_threads(
    conn: &rusqlite::Connection,
    listed: Vec<String>,
) -> Result<Vec<(LaneRecord, Option<crate::threads::ThreadRow>)>, StorageError> {
    let listed: std::collections::BTreeSet<_> = listed.into_iter().collect();
    let mut unlisted = Vec::new();
    for id in crate::repo::lanes::live_thread_ids(conn)? {
        if listed.contains(&id) {
            continue;
        }
        if let Some(lane) = crate::repo::lanes::get_by_thread(conn, &id)? {
            let row = crate::repo::threads::get(conn, &id)?;
            unlisted.push((lane, row));
        }
    }
    Ok(unlisted)
}

const CLOSE_SELECT: &str = "SELECT l.lane_id,l.thread_id,l.current_close_id,COALESCE(c.archive_at_ns,l.close_archived_at_ns),l.request_revision,l.management_revision
    FROM lanes l LEFT JOIN lane_closes c ON c.close_id=l.current_close_id AND c.lane_id=l.lane_id";
const LIVE: &str = "l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)";

/// The lane whose explicit-close grace has run out (`explicit_close_at_ns <= ?1`) and that has not been
/// archived yet, oldest first. A lane whose thread or root run is tombstoned is skipped: its writes are
/// fenced, and it must not hold back the candidates behind it. The probe and the writer share it.
pub(crate) const DUE_LANE_CLOSE: &str = "SELECT lane_id FROM lanes
    WHERE explicit_close_at_ns IS NOT NULL AND close_archived_at_ns IS NULL AND explicit_close_at_ns <= ?1
      AND NOT EXISTS (SELECT 1 FROM thread_tombstones t WHERE t.thread_id=lanes.thread_id)
      AND NOT EXISTS (SELECT 1 FROM run_tombstones r WHERE r.run_id=lanes.root_run_id)
    ORDER BY explicit_close_at_ns, lane_id LIMIT 1";

fn decode_close(row: &Row<'_>) -> rusqlite::Result<CloseProjection> {
    Ok(CloseProjection {
        lane_id: row.get(0)?,
        thread_id: row.get(1)?,
        current_close_id: row.get(2)?,
        archive_at_ns: row.get(3)?,
        request_revision: row.get(4)?,
        management_revision: row.get(5)?,
    })
}

fn close_projection(
    conn: &Connection,
    lane: &str,
) -> Result<Option<CloseProjection>, StorageError> {
    Ok(conn
        .prepare_cached(&format!("{CLOSE_SELECT} WHERE l.lane_id=?1 AND {LIVE}"))?
        .query_row([lane], decode_close)
        .optional()?)
}

fn stale() -> StorageError {
    StorageError::LaneManagement(
        crate::lane_management::LaneManagementError::StaleManagementRevision,
    )
}

fn membership_snapshot(
    conn: &rusqlite::Connection,
    thread_ids: Vec<String>,
) -> Result<SidebarProjectionSnapshot, StorageError> {
    let ids = serde_json::to_string(&thread_ids)
        .map_err(|e| StorageError::Serialization(e.to_string()))?;
    let (lanes, projection_pending) = crate::repo::lanes::projection_lanes(conn, &ids)?;
    let mut revision_floors = BTreeMap::new();
    let mut floors = conn.prepare_cached("SELECT thread_id,COALESCE(archive_revision,0),COALESCE(pin_revision,0) FROM threads WHERE thread_id IN (SELECT value FROM json_each(?1))")?;
    for row in floors.query_map([&ids], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))? {
        let (id, revisions) = row?;
        revision_floors.insert(id, revisions);
    }
    let mut closes = conn.prepare_cached(&format!(
        "{CLOSE_SELECT} WHERE l.thread_id IN (SELECT value FROM json_each(?1)) AND {LIVE}"
    ))?;
    let closes = closes
        .query_map([&ids], decode_close)?
        .collect::<Result<_, _>>()?;
    let fence = SidebarMembershipFence {
        closes,
        topology_revision: crate::repo::lane_management::topology_revision(conn)?,
        management_revisions: lanes
            .iter()
            .map(|lane| (lane.lane_id.clone(), lane.management_revision))
            .collect(),
    };
    Ok(SidebarProjectionSnapshot {
        fence,
        lanes,
        projection_pending,
        revision_floors,
    })
}
