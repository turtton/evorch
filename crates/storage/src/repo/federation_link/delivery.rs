//! Accepted notices as a source of the lane outbox (ADR 0050 §3.6). The outbox row is reserved
//! in the transaction that accepts the notice, under the same key the receipt later carries.
use super::*;
use crate::lane_delivery::LaneDeliveryClaim;
use crate::repo::lane_delivery::OutboxNotice;

/// The one key of a notice in the outbox, the receipt and the presentation.
#[must_use]
pub fn notification_id_of(binding_id: &str, stream: &str, notice_id: &str) -> String {
    format!(
        "fed-{}",
        &sha_hex(&format!("{binding_id}\0{stream}\0{notice_id}"))[..40]
    )
}

pub(crate) fn reserve_in(
    tx: &Transaction<'_>,
    binding_id: &str,
    stream: &str,
    notice_id: &str,
    kind: &str,
    lane_id: Option<&str>,
    lead: &str,
) -> Result<(), StorageError> {
    let tombstoned: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id=?1)",
        [lead],
        |r| r.get(0),
    )?;
    if tombstoned {
        return Ok(());
    }
    let id = notification_id_of(binding_id, stream, notice_id);
    let key = format!("{binding_id}:{stream}:{}", lane_id.unwrap_or("-"));
    if kind == "milestone" {
        // Only the newest milestone of a lane matters while none has been presented.
        tx.execute(
            "UPDATE lane_notifications SET state='obsolete' WHERE source_kind='federation' AND event_kind='milestone' AND state='pending' AND receipt_prompt_id IS NULL AND claim_epoch IS NULL AND source_key=?1",
            [&key],
        )?;
    }
    let payload = serde_json::to_string(&FederationNoticeRef {
        notification_id: id.clone(),
        destination_thread_id: lead.to_owned(),
    })
    .map_err(|_| StorageError::Serialization("a notice reference cannot be serialized".into()))?;
    tx.execute(
        "INSERT OR IGNORE INTO lane_notifications(notification_id,source_kind,federation_key,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload) VALUES (?1,'federation',?2,1,?3,?4,'federation',?5,?6)",
        params![id, key, kind, notice_id, lead, payload],
    )?;
    Ok(())
}

fn stored(row: &Row<'_>) -> rusqlite::Result<StoredNotice> {
    Ok(StoredNotice {
        binding_id: row.get(0)?,
        stream: row.get(1)?,
        seq: to_u64(row.get(2)?),
        notice_id: row.get(3)?,
        lane_id: row.get(4)?,
        remote_lane_id: row.get(5)?,
        kind: row.get(6)?,
        terminal: row.get::<_, i64>(7)? != 0,
        body_json: row.get(8)?,
        state: row.get(9)?,
        reason: row.get(10)?,
        destination_thread_id: row.get(11)?,
    })
}

const NOTICE_COLUMNS: &str = "binding_id,stream,seq,notice_id,lane_id,remote_lane_id,kind,terminal,body_json,state,reason,destination_thread_id";

pub fn notice_of(
    conn: &Connection,
    notification_id: &str,
) -> Result<Option<StoredNotice>, StorageError> {
    Ok(conn
        .query_row(
            &format!("SELECT {NOTICE_COLUMNS} FROM federation_notices WHERE notification_id=?1"),
            [notification_id],
            stored,
        )
        .optional()?)
}

/// Every notice a binding accepted or set aside, oldest first.
pub fn notices(conn: &Connection, binding_id: &str) -> Result<Vec<StoredNotice>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {NOTICE_COLUMNS} FROM federation_notices WHERE binding_id=?1 ORDER BY stream,seq"
    ))?;
    Ok(statement
        .query_map([binding_id], stored)?
        .collect::<Result<Vec<_>, _>>()?)
}

pub(crate) fn pending_destinations(
    conn: &Connection,
    after: &str,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT thread_id FROM (
           SELECT destination_thread_id AS thread_id FROM lane_notifications
           WHERE source_kind='federation' AND state='pending'
             AND destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
           UNION
           SELECT d.thread_id FROM lane_delivery_destinations d
           JOIN run_contexts c ON c.run_id=json_extract(d.owner_json,'$.root_run_id')
           WHERE d.stopped=0 AND c.parent_run_id IS NULL
             AND c.terminal_phase IN ('Checkpoint','Error','Done')
             AND c.run_id NOT IN (SELECT run_id FROM run_tombstones)
             AND d.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
             AND CASE WHEN json_valid(c.config_json)
               THEN json_extract(c.config_json,'$.harness_notice_pending')=1 ELSE 0 END
         ) WHERE thread_id>?1 ORDER BY thread_id LIMIT 20",
    )?;
    Ok(statement
        .query_map([after], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

impl OutboxNotice for FederationNoticeRef {
    const CLAIM_MAX: usize = crate::lane_delivery::LANE_DELIVERY_PAGE_MAX;
    const LIVE_NOTICE: &'static str = "n.source_kind='federation' AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)";
    const RECEIPT_PREFIX: &'static str = "harness-notice:";
    const PROVENANCE_KIND: &'static str = "harness_notice";
    const ELIGIBLE_QUERY: &'static str = concat!(
        "WITH eligible AS (SELECT n.payload,n.notification_id,n.event_kind,n.rowid AS position FROM lane_notifications n
           WHERE n.source_kind='federation' AND n.destination_thread_id=?1 AND n.state='pending'
             AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones))
         SELECT payload,notification_id FROM eligible
         WHERE ?2 OR EXISTS(SELECT 1 FROM eligible WHERE event_kind IN (",
        "'ready','failed','question','ended','start_failed','op_rejected','binding_halted','lanes_lost','link_refused','journal_quarantined'",
        ")) ORDER BY position LIMIT 20"
    );

    fn notification_id(&self) -> &str {
        &self.notification_id
    }

    fn presentation_reservation(
        &self,
        conn: &Connection,
        _destination: &str,
    ) -> Result<usize, StorageError> {
        let length: Option<i64> = conn
            .query_row(
                "SELECT length(CAST(body_json AS BLOB)) FROM federation_notices WHERE notification_id=?1",
                [&self.notification_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(usize::try_from(length.unwrap_or(0))
            .unwrap_or(usize::MAX)
            .min(PRESENTED_BODY_MAX_BYTES))
    }

    fn provenance(&self) -> crate::HostInputProvenance {
        crate::HostInputProvenance::HarnessNotice {
            notification_id: self.notification_id.clone(),
            destination_thread_id: self.destination_thread_id.clone(),
        }
    }

    fn validate(
        &self,
        conn: &Connection,
        claim: &LaneDeliveryClaim<Self>,
        received: bool,
    ) -> Result<(), StorageError> {
        if self.destination_thread_id != claim.destination_thread_id {
            return Err(StorageError::LaneDeliveryConflict("stale_notification"));
        }
        if received {
            return Ok(());
        }
        match notice_of(conn, &self.notification_id)? {
            Some(notice) if notice.state == "accepted" => Ok(()),
            _ => Err(StorageError::LaneDeliveryConflict("stale_notification")),
        }
    }

    fn adopt(
        &self,
        _conn: &Connection,
        _claim: &LaneDeliveryClaim<Self>,
        _now_ns: i64,
        _auto_fix_enabled: bool,
        _wake_sources: &mut std::collections::HashSet<String>,
    ) -> Result<(), StorageError> {
        Ok(())
    }
}

/// The lead's durable references to notices of lanes on cluster cores (accepted or already
/// presented), after `after` in notification-id order, for the inbox mode of `lane_list`.
pub fn inbox(
    conn: &Connection,
    destination: &str,
    after: &str,
) -> Result<Vec<(String, serde_json::Value)>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT n.notification_id,n.event_kind,n.state,f.lane_id,f.remote_lane_id,f.notice_id
         FROM lane_notifications n JOIN federation_notices f ON f.notification_id=n.notification_id
         WHERE n.source_kind='federation' AND n.destination_thread_id=?1 AND n.notification_id>?2
           AND n.state!='obsolete' AND f.state='accepted'
         ORDER BY n.notification_id LIMIT 20",
    )?;
    let rows = statement
        .query_map(params![destination, after], |r| {
            let id: String = r.get(0)?;
            Ok((
                id.clone(),
                serde_json::json!({
                    "notification_id": id,
                    "source": "federation",
                    "kind": r.get::<_, String>(1)?,
                    "state": r.get::<_, String>(2)?,
                    "lane_id": r.get::<_, Option<String>>(3)?,
                    "remote_lane_id": r.get::<_, String>(4)?,
                    "notice_id": r.get::<_, String>(5)?,
                }),
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}
