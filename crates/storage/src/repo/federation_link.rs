//! Local side of core federation (ADR 0050). See `crate::federation_link` for the types.
//!
//! Every entry point is one transaction. A page of the cluster's journal is accepted in one:
//! its notices, the lead's outbox rows and the cursor commit together or not at all.
use crate::{StorageError, federation_link::*};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod accept;
mod delivery;
mod lanes;
mod ops;

pub(crate) use accept::accept_page;
pub(crate) use delivery::*;
pub(crate) use lanes::*;
pub(crate) use ops::*;

pub(crate) fn reject(code: &'static str) -> StorageError {
    StorageError::FederationRejected(code)
}
pub(crate) fn tx(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}
pub(crate) fn sha_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
pub(crate) fn to_i64(value: u64) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::OutOfRange("federation sequence"))
}
pub(crate) fn to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// The name this core goes by toward every cluster.
pub fn peer_id(conn: &Connection) -> Result<String, StorageError> {
    Ok(conn.query_row(
        "SELECT peer_id FROM federation_link_identity WHERE id=1",
        [],
        |r| r.get(0),
    )?)
}

/// A binding is the registered `(kube context, namespace)`; the workload that serves it is only
/// where the link currently connects.
#[must_use]
pub fn binding_id(kube_context: &str, namespace: &str) -> String {
    sha_hex(&format!("{kube_context}\0{namespace}"))[..32].to_owned()
}

pub fn ensure_binding(
    conn: &Connection,
    cluster: &str,
    kube_context: &str,
    namespace: &str,
) -> Result<String, StorageError> {
    let id = binding_id(kube_context, namespace);
    conn.execute(
        "INSERT INTO federation_bindings(binding_id,cluster,kube_context,namespace) VALUES (?1,?2,?3,?4) ON CONFLICT(binding_id) DO UPDATE SET cluster=excluded.cluster",
        params![id, cluster, kube_context, namespace],
    )?;
    Ok(id)
}

fn binding_from(row: &Row<'_>) -> rusqlite::Result<Binding> {
    let anchor = match (
        row.get::<_, Option<String>>(7)?,
        row.get::<_, Option<String>>(8)?,
    ) {
        (Some(notice_id), Some(body_sha256)) => Some(Anchor {
            notice_id,
            body_sha256,
        }),
        _ => None,
    };
    let halted = row.get::<_, Option<String>>(9)?.map(|reason| Halted {
        reason,
        detail: row
            .get::<_, Option<String>>(10)
            .ok()
            .flatten()
            .unwrap_or_default(),
        at_ns: row.get::<_, Option<i64>>(11).ok().flatten().unwrap_or(0),
    });
    Ok(Binding {
        binding_id: row.get(0)?,
        cluster: row.get(1)?,
        kube_context: row.get(2)?,
        namespace: row.get(3)?,
        instance_id: row.get(4)?,
        cursor: to_u64(row.get(5)?),
        head_seen: to_u64(row.get(6)?),
        anchor,
        halted,
        questions_dirty: row.get::<_, i64>(12)? != 0,
    })
}

const BINDING_COLUMNS: &str = "binding_id,cluster,kube_context,namespace,instance_id,cursor,head_seen,anchor_notice_id,anchor_sha,halted_reason,halted_detail,halted_at_ns,questions_dirty";

pub fn binding(conn: &Connection, id: &str) -> Result<Option<Binding>, StorageError> {
    Ok(conn
        .query_row(
            &format!("SELECT {BINDING_COLUMNS} FROM federation_bindings WHERE binding_id=?1"),
            [id],
            binding_from,
        )
        .optional()?)
}

pub fn bindings(conn: &Connection) -> Result<Vec<Binding>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {BINDING_COLUMNS} FROM federation_bindings ORDER BY binding_id"
    ))?;
    let rows = statement
        .query_map([], binding_from)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A binding the link has something to do for: a lane that has not ended, an operation not yet
/// answered, or journal rows it knows exist and has not accepted. A halted binding has nothing.
pub fn binding_has_work(conn: &Connection, id: &str) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM federation_bindings b WHERE b.binding_id=?1 AND b.halted_reason IS NULL AND (
           b.head_seen>b.cursor
           OR EXISTS(SELECT 1 FROM federated_lanes l WHERE l.binding_id=b.binding_id AND l.state IN ('opening','open'))
           OR EXISTS(SELECT 1 FROM federation_outbound o WHERE o.binding_id=b.binding_id AND o.state='pending')))",
        [id],
        |r| r.get(0),
    )?)
}

/// Whether any binding has work; an idle core stays up while one does.
pub fn any_work(conn: &Connection) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM federation_bindings b WHERE b.halted_reason IS NULL AND (
           b.head_seen>b.cursor
           OR EXISTS(SELECT 1 FROM federated_lanes l WHERE l.binding_id=b.binding_id AND l.state IN ('opening','open'))
           OR EXISTS(SELECT 1 FROM federation_outbound o WHERE o.binding_id=b.binding_id AND o.state='pending')))",
        [],
        |r| r.get(0),
    )?)
}

/// Stop a binding for good. Operations that may have reached the cluster become `unknown`;
/// each lead with a live lane there is told once. Calling it again changes nothing.
pub(crate) fn halt_in(
    tx: &Transaction<'_>,
    binding_id: &str,
    reason: &str,
    detail: &str,
    now: i64,
) -> Result<(), StorageError> {
    let changed = tx.execute(
        "UPDATE federation_bindings SET halted_reason=?2,halted_detail=?3,halted_at_ns=?4 WHERE binding_id=?1 AND halted_reason IS NULL",
        params![binding_id, reason, detail, now],
    )?;
    if changed == 0 {
        return Ok(());
    }
    tx.execute(
        "UPDATE federation_outbound SET state='unknown' WHERE binding_id=?1 AND state='pending' AND attempted=1",
        [binding_id],
    )?;
    let leads = {
        let mut statement = tx.prepare(
            "SELECT DISTINCT lead_thread_id FROM federated_lanes WHERE binding_id=?1 AND state IN ('opening','open')",
        )?;
        statement
            .query_map([binding_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for lead in leads {
        local_notice_in(
            tx,
            binding_id,
            &lead,
            None,
            "binding_halted",
            "halted",
            &json!({"reason": reason, "detail": detail}),
            now,
        )?;
    }
    Ok(())
}

pub fn halt(
    conn: &Connection,
    binding_id: &str,
    reason: &str,
    detail: &str,
    now: i64,
) -> Result<(), StorageError> {
    let tx = tx(conn)?;
    halt_in(&tx, binding_id, reason, detail, now)?;
    tx.commit()?;
    Ok(())
}

/// What the cluster says about itself when this core registers, checked against what it has
/// accepted. A cluster that is not the one this binding has followed, or one whose journal is
/// behind a position this core has already accepted, stops the binding.
pub fn register_result(
    conn: &Connection,
    binding_id: &str,
    registration: &Registration,
    now: i64,
) -> Result<RegisterOutcome, StorageError> {
    let tx = tx(conn)?;
    let current = binding(&tx, binding_id)?.ok_or_else(|| reject("unknown_binding"))?;
    if let Some(halted) = current.halted {
        return Ok(RegisterOutcome::Halted(halted.reason));
    }
    let head = registration.head_seq;
    let verdict: Option<(&'static str, String)> = match current.instance_id.as_deref() {
        None => None,
        Some(stored) if stored != registration.instance_id => Some((
            halt::INSTANCE_MISMATCH,
            format!("the cluster reports instance {}", registration.instance_id),
        )),
        Some(_) if head < current.cursor => Some((
            halt::CURSOR_AHEAD,
            format!(
                "the cluster's journal ends at {head} but {} was accepted",
                current.cursor
            ),
        )),
        Some(_) if head < current.head_seen => Some((
            halt::JOURNAL_REGRESSED,
            format!(
                "the cluster's journal ends at {head} but it reported {} before",
                current.head_seen
            ),
        )),
        Some(_)
            if head == current.cursor
                && current.cursor > 0
                && registration.anchor.as_ref().map(|(_, a)| a) != current.anchor.as_ref() =>
        {
            Some((
                halt::JOURNAL_DIVERGED,
                format!("the row at {} is not the one accepted", current.cursor),
            ))
        }
        Some(_) => None,
    };
    if let Some((reason, detail)) = verdict {
        halt_in(&tx, binding_id, reason, &detail, now)?;
        tx.commit()?;
        return Ok(RegisterOutcome::Halted(reason.to_owned()));
    }
    tx.execute(
        "UPDATE federation_bindings SET instance_id=COALESCE(instance_id,?2),head_seen=MAX(head_seen,?3) WHERE binding_id=?1",
        params![binding_id, registration.instance_id, to_i64(head)?],
    )?;
    tx.commit()?;
    Ok(RegisterOutcome::Ready)
}

/// A notice this core raises about the link or an operation, for one lead. It goes through the
/// same outbox as the cluster's notices, once per `key`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn local_notice_in(
    tx: &Transaction<'_>,
    binding_id: &str,
    lead: &str,
    lane_id: Option<&str>,
    kind: &str,
    key: &str,
    body: &Value,
    now: i64,
) -> Result<(), StorageError> {
    let _ = now;
    // The destination is part of the identity: every lead of the binding is told, once each.
    let notice_id = format!("local:{kind}:{key}:{}:{lead}", lane_id.unwrap_or("-"));
    let known: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM federation_notices WHERE binding_id=?1 AND stream='local' AND notice_id=?2)",
        params![binding_id, notice_id],
        |r| r.get(0),
    )?;
    if known {
        return Ok(());
    }
    let seq: i64 = tx.query_row(
        "SELECT COALESCE(MAX(seq),0)+1 FROM federation_notices WHERE binding_id=?1 AND stream='local'",
        [binding_id],
        |r| r.get(0),
    )?;
    let mut body = body.clone();
    body["kind"] = json!(kind);
    if let Some(lane) = lane_id {
        body["lane_id"] = json!(lane);
    }
    let text = body.to_string();
    let hash = sha_hex(&text);
    tx.execute(
        "INSERT INTO federation_notices(binding_id,stream,seq,notice_id,lane_id,remote_lane_id,kind,terminal,envelope_sha,body_sha256,body_json,state,destination_thread_id,notification_id) VALUES (?1,'local',?2,?3,?4,'',?5,0,?6,?6,?7,'accepted',?8,?9)",
        params![
            binding_id,
            seq,
            notice_id,
            lane_id,
            kind,
            hash,
            text,
            lead,
            delivery::notification_id_of(binding_id, "local", &notice_id)
        ],
    )?;
    delivery::reserve_in(tx, binding_id, "local", &notice_id, kind, lane_id, lead)
}
