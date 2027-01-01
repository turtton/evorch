//! Cluster side of core federation (ADR 0050). See `crate::federation` for the types.
//!
//! Everything here runs inside a transaction the caller owns, except the entry points that say
//! otherwise. The journal rows are written in the transaction of the source write that makes the
//! notice, so a notice that cannot be recorded fails that write instead of being lost.
use crate::{
    StorageError,
    federation::*,
    lanes::{LaneRecord, LatestReportUnreadable},
};
use event_bus::lane::{LaneNotification, LaneNotificationKind};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn reject(code: &'static str) -> StorageError {
    StorageError::FederationRejected(code)
}
fn tx(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}
fn sha_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
fn to_i64(value: u64) -> Result<i64, StorageError> {
    i64::try_from(value).map_err(|_| StorageError::OutOfRange("federation sequence"))
}
fn to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn peer16(peer_id: &str) -> String {
    sha_hex(peer_id)[..16].to_owned()
}
/// The thread id a peer's proxy lead has. No thread row exists under it.
pub fn proxy_thread_id(peer_id: &str) -> String {
    format!("fed-proxy-{}", peer16(peer_id))
}
/// The run id the proxy acts as; instructions and closes of the peer carry it.
pub fn external_run_id(peer_id: &str) -> String {
    format!("federation:{}", peer16(peer_id))
}

pub fn instance_id(conn: &Connection) -> Result<String, StorageError> {
    Ok(conn.query_row(
        "SELECT instance_id FROM federation_state WHERE id=1",
        [],
        |r| r.get(0),
    )?)
}

/// Give the cluster a new instance id. A cluster whose database was restored from a backup
/// does this before it serves a request, so a request sent to the old state is refused.
pub fn rotate_instance(conn: &Connection) -> Result<String, StorageError> {
    let tx = tx(conn)?;
    tx.execute(
        "UPDATE federation_state SET instance_id=lower(hex(randomblob(16))) WHERE id=1",
        [],
    )?;
    let instance = instance_id(&tx)?;
    tx.commit()?;
    Ok(instance)
}

pub(crate) fn peer_of_proxy(
    conn: &Connection,
    thread_id: &str,
) -> Result<Option<String>, StorageError> {
    if !thread_id.starts_with("fed-proxy-") {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT peer_id FROM federation_peers WHERE proxy_thread_id=?1",
            [thread_id],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn is_active_for(
    conn: &Connection,
    peer_id: &str,
    lane_id: &str,
) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM federation_lanes WHERE remote_lane_id=?1 AND peer_id=?2 AND state='active')",
        params![lane_id, peer_id],
        |r| r.get(0),
    )?)
}

fn head_seq(conn: &Connection, peer_id: &str) -> Result<u64, StorageError> {
    Ok(to_u64(conn.query_row(
        "SELECT COALESCE(MAX(seq),0) FROM federation_journal WHERE peer_id=?1",
        [peer_id],
        |r| r.get(0),
    )?))
}

fn anchor_at(
    conn: &Connection,
    peer_id: &str,
    seq: u64,
) -> Result<Option<JournalAnchor>, StorageError> {
    if seq == 0 {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT seq,notice_id,body_sha256 FROM federation_journal WHERE peer_id=?1 AND seq=?2",
            params![peer_id, to_i64(seq)?],
            |r| {
                Ok(JournalAnchor {
                    seq: to_u64(r.get(0)?),
                    notice_id: r.get(1)?,
                    body_sha256: r.get(2)?,
                })
            },
        )
        .optional()?)
}

/// Register (or find again) a peer and say where its stream stands. A peer that registers again
/// after a restart learns the same instance and the current head.
pub fn register_peer(
    conn: &Connection,
    peer_id: &str,
    at_ns: i64,
) -> Result<PeerRegistration, StorageError> {
    let tx = tx(conn)?;
    tx.execute(
        "INSERT OR IGNORE INTO federation_peers(peer_id,proxy_thread_id,registered_at_ns) VALUES (?1,?2,?3)",
        params![peer_id, proxy_thread_id(peer_id), at_ns],
    )?;
    let head = head_seq(&tx, peer_id)?;
    let registration = PeerRegistration {
        instance_id: instance_id(&tx)?,
        head_seq: head,
        anchor: anchor_at(&tx, peer_id, head)?,
    };
    tx.commit()?;
    Ok(registration)
}

/// The fence of every request but registration, checked before any effect.
pub fn require_peer(
    conn: &Connection,
    peer_id: &str,
    expected_instance: &str,
) -> Result<(), StorageError> {
    if instance_id(conn)? != expected_instance {
        return Err(reject("instance_mismatch"));
    }
    let known: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM federation_peers WHERE peer_id=?1)",
        [peer_id],
        |r| r.get(0),
    )?;
    if !known {
        return Err(reject("unknown_peer"));
    }
    Ok(())
}

struct Relation {
    peer_id: String,
    local_lane_id: String,
    ended: bool,
    terminal_seq: Option<u64>,
}

fn relation(conn: &Connection, remote_lane_id: &str) -> Result<Option<Relation>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT peer_id,local_lane_id,state,terminal_seq FROM federation_lanes WHERE remote_lane_id=?1",
            [remote_lane_id],
            |r| {
                Ok(Relation {
                    peer_id: r.get(0)?,
                    local_lane_id: r.get(1)?,
                    ended: r.get::<_, String>(2)? == "ended",
                    terminal_seq: r.get::<_, Option<i64>>(3)?.map(to_u64),
                })
            },
        )
        .optional()?)
}

/// The lane an operation names, when it belongs to the peer and its relationship is active.
fn active_lane(
    conn: &Connection,
    peer_id: &str,
    remote_lane_id: &str,
) -> Result<LaneRecord, StorageError> {
    let relation = relation(conn, remote_lane_id)?.ok_or_else(|| reject("unknown_lane"))?;
    if relation.peer_id != peer_id {
        return Err(reject("peer_mismatch"));
    }
    if relation.ended {
        return Err(reject("federation_ended"));
    }
    crate::repo::lanes::get(conn, remote_lane_id)?.ok_or_else(|| reject("unknown_lane"))
}

fn notice_id(lane_id: &str, management_revision: u64, kind: &str, key: &str) -> String {
    let encoded =
        serde_json::to_string(&(lane_id, management_revision, kind, key)).unwrap_or_default();
    format!("ln-{}", sha_hex(&encoded))
}

/// Append one row for a lane's relationship, unless the relationship ended or the notice is
/// already in the journal. A terminal row ends the relationship in the same transaction.
fn journal_event(
    conn: &Connection,
    remote_lane_id: &str,
    kind: &str,
    notice_id: &str,
    mut body: Value,
    terminal: bool,
    at_ns: i64,
) -> Result<(), StorageError> {
    let relation = relation(conn, remote_lane_id)?.ok_or_else(|| reject("unknown_lane"))?;
    if relation.ended {
        return Ok(());
    }
    let peer = relation.peer_id;
    let known: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM federation_journal WHERE peer_id=?1 AND notice_id=?2)",
        params![peer, notice_id],
        |r| r.get(0),
    )?;
    if known {
        return Ok(());
    }
    body["kind"] = json!(kind);
    body["lane_id"] = json!(remote_lane_id);
    body["local_lane_id"] = json!(relation.local_lane_id);
    // The lead's side cuts the tail of a longer body when it presents it, which could drop the
    // count of withdrawn instructions: a body that reports one is made to fit that limit here.
    let limit = if body["withdrawn_instructions"]
        .as_u64()
        .is_some_and(|count| count > 0)
    {
        crate::federation_link::PRESENTED_BODY_MAX_BYTES
    } else {
        JOURNAL_BODY_MAX_BYTES
    };
    let body_json = fit(&mut body, limit);
    crate::entity::SecretGuard::from_env().check_text("federation_journal", "body", &body_json)?;
    let seq = head_seq(conn, &peer)? + 1;
    conn.execute(
        "INSERT INTO federation_journal(peer_id,seq,notice_id,remote_lane_id,local_lane_id,kind,terminal,body_json,body_sha256,created_at_ns) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            peer,
            to_i64(seq)?,
            notice_id,
            remote_lane_id,
            relation.local_lane_id,
            kind,
            i64::from(terminal),
            body_json,
            sha_hex(&body_json),
            at_ns
        ],
    )?;
    if terminal {
        conn.execute(
            "UPDATE federation_lanes SET state='ended',terminal_seq=?2 WHERE remote_lane_id=?1 AND state='active'",
            params![remote_lane_id, to_i64(seq)?],
        )?;
        if kind == "closed" {
            // A lead change or detach re-routes the questions itself; a close leaves the lead
            // in place, so its unanswered questions are handed to the user here.
            let proxy = proxy_thread_id(&peer);
            crate::repo::lane_delivery::route_open_questions_to_user(conn, remote_lane_id, &proxy)?;
        }
    }
    Ok(())
}

/// Serialize a body, cutting its longest strings until it fits a row. A cut body says so.
fn fit(body: &mut Value, limit: usize) -> String {
    let mut text = body.to_string();
    let mut rounds = 0;
    while text.len() > limit && rounds < 64 {
        body["truncated"] = json!(true);
        let excess = text.len() - limit;
        if !shorten_longest(body, excess + 256) {
            break;
        }
        text = body.to_string();
        rounds += 1;
    }
    text
}

fn shorten_longest(value: &mut Value, by: usize) -> bool {
    fn longest<'a>(value: &'a mut Value, best: &mut Option<&'a mut String>) {
        match value {
            Value::String(s) => {
                if best.as_ref().is_none_or(|b| b.len() < s.len()) {
                    *best = Some(s);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| longest(v, best)),
            Value::Object(map) => map.values_mut().for_each(|v| longest(v, best)),
            _ => {}
        }
    }
    let mut best = None;
    longest(value, &mut best);
    let Some(text) = best else {
        return false;
    };
    if text.len() <= 16 {
        return false;
    }
    let mut keep = text.len().saturating_sub(by).max(8);
    while !text.is_char_boundary(keep) {
        keep -= 1;
    }
    text.truncate(keep);
    true
}

/// The journal row for a notice that was addressed to a peer's proxy lead.
pub(crate) fn journal_notice(
    conn: &Connection,
    notice: &LaneNotification,
    lane: &LaneRecord,
    event_kind: &str,
    notice_id: &str,
) -> Result<(), StorageError> {
    let (body, terminal) = notice_body(conn, notice, lane)?;
    journal_event(
        conn,
        &lane.lane_id,
        event_kind,
        notice_id,
        body,
        terminal,
        notice.created_at_ns,
    )
}

fn report_json(conn: &Connection, lane: &LaneRecord, seq: u64) -> Result<Value, StorageError> {
    let report = if seq == 0 {
        None
    } else {
        crate::repo::lanes::report_at(conn, &lane.lane_id, seq)?
    };
    Ok(report.map_or(Value::Null, |r| {
        json!({
            "report_seq": r.report_seq,
            "status": r.status,
            "summary": r.summary,
            "artifact_refs": r.artifact_refs,
            "artifact_revision": r.artifact_revision,
            "needs_human": r.needs_human,
            "reason_code": r.reason_code,
            "brief_revision": r.brief_revision,
            "management_revision": r.management_revision,
        })
    }))
}

/// [`report_json`] of the lane's latest report at a per-lane isolation boundary (#1899): a row
/// that no longer decodes is `Ok(Err(..))` for this lane alone, logged; any other failure still
/// fails the whole read (see `StorageError::is_data_decode_error`).
fn latest_report_state(
    conn: &Connection,
    lane: &LaneRecord,
) -> Result<Result<Value, LatestReportUnreadable>, StorageError> {
    match report_json(conn, lane, lane.latest_report_seq) {
        Ok(report) => Ok(Ok(report)),
        Err(e) if e.is_data_decode_error() => {
            tracing::warn!(
                lane_id = %lane.lane_id,
                report_seq = lane.latest_report_seq,
                error = %e,
                "lane latest report cannot be decoded; its status read shows it as unreadable"
            );
            Ok(Err(LatestReportUnreadable))
        }
        Err(e) => Err(e),
    }
}

fn request_revision(conn: &Connection, lane_id: &str) -> Result<u64, StorageError> {
    Ok(conn.query_row(
        "SELECT request_revision FROM lanes WHERE lane_id=?1",
        [lane_id],
        |r| r.get(0),
    )?)
}

fn notice_body(
    conn: &Connection,
    notice: &LaneNotification,
    lane: &LaneRecord,
) -> Result<(Value, bool), StorageError> {
    let mut terminal = false;
    let mut body = json!({"management_revision": notice.management_revision});
    match &notice.kind {
        LaneNotificationKind::Ready {
            request_revision, ..
        } => {
            body["report"] = report_json(
                conn,
                lane,
                notice.report_seq.unwrap_or(lane.latest_report_seq),
            )?;
            body["request_revision"] = json!(request_revision);
        }
        LaneNotificationKind::Failed { episode, .. } => {
            body["report"] = report_json(
                conn,
                lane,
                notice.report_seq.unwrap_or(lane.latest_report_seq),
            )?;
            body["episode"] = json!(episode);
        }
        LaneNotificationKind::Milestone => {
            body["report"] = report_json(
                conn,
                lane,
                notice.report_seq.unwrap_or(lane.latest_report_seq),
            )?;
        }
        LaneNotificationKind::Question {
            question_id,
            routing_revision,
        }
        | LaneNotificationKind::UserAnswered {
            question_id,
            routing_revision,
        } => {
            let question = crate::repo::user_questions::get(conn, question_id)?;
            body["question_id"] = json!(question_id);
            body["routing_revision"] = json!(routing_revision);
            body["question"] = serde_json::to_value(question).map_err(|_| {
                StorageError::Serialization("a question cannot be serialized".into())
            })?;
        }
        LaneNotificationKind::Closed { close_id } => {
            terminal = true;
            let payload: Option<String> = conn
                .query_row(
                    "SELECT payload FROM lane_closes WHERE close_id=?1",
                    [close_id],
                    |r| r.get(0),
                )
                .optional()?;
            let close: Value = payload
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| StorageError::Serialization("a stored lane close is not JSON".into()))?
                .unwrap_or(Value::Null);
            body["close_id"] = json!(close_id);
            for key in [
                "kind",
                "ready_seq",
                "note",
                "artifact_refs",
                "artifact_revision",
                "closed_revision",
                "at_ns",
                "withdrawn_instructions",
            ] {
                body[key] = close.get(key).cloned().unwrap_or(Value::Null);
            }
        }
        LaneNotificationKind::Intervention { input_id } => {
            let receipts =
                crate::repo::host_input_receipt::for_ids(conn, std::slice::from_ref(input_id))?;
            body["input_id"] = json!(input_id);
            body["text"] = json!(receipts.first().map(|r| r.text.clone()));
        }
        LaneNotificationKind::Nudge { episode_id } => body["episode_id"] = json!(episode_id),
        LaneNotificationKind::InstructionsWithdrawn {
            withdrawn_instructions,
            cause,
            change_revision,
        } => {
            body["withdrawn_instructions"] = json!(withdrawn_instructions);
            body["cause"] = json!(cause);
            body["change_revision"] = json!(change_revision);
        }
        _ => {}
    }
    Ok((body, terminal))
}

/// End a lane's relationship with its peer: the one terminal row, written with the change that
/// ends it. Nothing follows it.
pub(crate) fn end_relationship(
    conn: &Connection,
    lane_id: &str,
    reason: &str,
    at_ns: i64,
) -> Result<(), StorageError> {
    if relation(conn, lane_id)?.is_none() {
        return Ok(());
    }
    journal_event(
        conn,
        lane_id,
        "ended",
        &notice_id(lane_id, 0, "ended", "ended"),
        json!({"reason": reason}),
        true,
        at_ns,
    )
}

/// The lead that can answer the lane's questions: the lane's lead, unless it is a peer's proxy
/// whose relationship has ended. Federation is not resumed after its terminal record, so a
/// question asked later goes to the user of this core instead of to a lead nobody can reach.
pub(crate) fn answering_lead(
    conn: &Connection,
    lane: &LaneRecord,
) -> Result<Option<String>, StorageError> {
    let Some(lead) = lane.lead_thread_id.as_deref() else {
        return Ok(None);
    };
    if lead.starts_with("fed-proxy-")
        && relation(conn, &lane.lane_id)?.is_some_and(|relation| relation.ended)
    {
        return Ok(None);
    }
    Ok(Some(lead.to_owned()))
}

/// The lead of a lane changes: a proxy that stops being the lead ends its relationship.
pub(crate) fn lead_changed(
    conn: &Connection,
    lane_id: &str,
    old_lead: Option<&str>,
    new_lead: Option<&str>,
    at_ns: i64,
) -> Result<(), StorageError> {
    if old_lead.is_some_and(|lead| lead.starts_with("fed-proxy-")) && old_lead != new_lead {
        let reason = if new_lead.is_none() {
            "detached"
        } else {
            "lead_changed"
        };
        end_relationship(conn, lane_id, reason, at_ns)?;
    }
    Ok(())
}

/// Lanes of the threads being deleted end their relationships before the threads go.
pub(crate) fn threads_deleted(
    conn: &Connection,
    threads: &[String],
    at_ns: i64,
) -> Result<(), StorageError> {
    for thread in threads {
        let lane: Option<String> = conn
            .query_row(
                "SELECT l.lane_id FROM lanes l JOIN federation_lanes f ON f.remote_lane_id=l.lane_id WHERE l.thread_id=?1 AND f.state='active'",
                [thread],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(lane) = lane {
            end_relationship(conn, &lane, "lane_deleted", at_ns)?;
        }
    }
    Ok(())
}

/// A start that did not happen, told to the peer once per reason. `retryable` says whether the
/// lane stays recoverable (a provider that may come back) or the intent was blocked for good.
pub(crate) fn start_failed(
    conn: &Connection,
    lane_id: &str,
    reason: &str,
    retryable: bool,
    at_ns: i64,
) -> Result<(), StorageError> {
    if relation(conn, lane_id)?.is_none() {
        return Ok(());
    }
    journal_event(
        conn,
        lane_id,
        "start_failed",
        &notice_id(lane_id, 0, "start_failed", &sha_hex(reason)),
        json!({"reason": reason, "retryable": retryable}),
        false,
        at_ns,
    )
}

/// [`start_failed`] for a start that may still succeed, in a transaction of its own.
pub(crate) fn note_start_failure(
    conn: &Connection,
    lane_id: &str,
    reason: &str,
    at_ns: i64,
) -> Result<(), StorageError> {
    let tx = tx(conn)?;
    start_failed(&tx, lane_id, reason, true, at_ns)?;
    tx.commit()?;
    Ok(())
}

/// Read-only: rows after `after_seq`, the head, and the row the cursor stands on.
pub fn fetch_journal(
    conn: &Connection,
    peer_id: &str,
    expected_instance: &str,
    after_seq: u64,
    max_rows: u32,
    max_bytes: u32,
) -> Result<JournalPage, StorageError> {
    require_peer(conn, peer_id, expected_instance)?;
    let head = head_seq(conn, peer_id)?;
    if after_seq > head {
        return Err(reject("cursor_ahead"));
    }
    let mut statement = conn.prepare(
        "SELECT seq,notice_id,remote_lane_id,local_lane_id,kind,terminal,body_json,body_sha256 FROM federation_journal WHERE peer_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
    )?;
    let mut rows = Vec::new();
    let mut bytes = 0_usize;
    for row in statement.query_map(
        params![peer_id, to_i64(after_seq)?, i64::from(max_rows)],
        |r| {
            Ok(JournalRow {
                seq: to_u64(r.get(0)?),
                notice_id: r.get(1)?,
                remote_lane_id: r.get(2)?,
                local_lane_id: r.get(3)?,
                kind: r.get(4)?,
                terminal: r.get::<_, i64>(5)? != 0,
                body_json: r.get(6)?,
                body_sha256: r.get(7)?,
            })
        },
    )? {
        let row = row?;
        if !rows.is_empty() && bytes + row.body_json.len() > max_bytes as usize {
            break;
        }
        bytes += row.body_json.len();
        rows.push(row);
    }
    Ok(JournalPage {
        head_seq: head,
        anchor: anchor_at(conn, peer_id, after_seq)?,
        rows,
    })
}

fn pending_lead_questions(conn: &Connection, lane: &LaneRecord) -> Result<u64, StorageError> {
    let Some(lead) = lane.lead_thread_id.as_deref() else {
        return Ok(0);
    };
    Ok(to_u64(conn.query_row(
        "SELECT COUNT(*) FROM lane_question_routes r JOIN user_questions q ON q.id=r.question_id WHERE r.lane_id=?1 AND r.responder_thread_id=?2 AND r.management_revision=?3 AND q.answered=0 AND q.cancelled=0",
        params![lane.lane_id, lead, to_i64(lane.management_revision)?],
        |r| r.get(0),
    )?))
}

/// One lane's current values, from its own rows (never rebuilt from the journal).
fn lane_state(
    conn: &Connection,
    remote_lane_id: &str,
) -> Result<Option<LaneStateRecord>, StorageError> {
    let Some(relation) = relation(conn, remote_lane_id)? else {
        return Ok(None);
    };
    let state = match crate::repo::lanes::get(conn, remote_lane_id)? {
        Some(lane) => {
            let close: Option<String> = conn
                .query_row(
                    "SELECT c.payload FROM lanes l JOIN lane_closes c ON c.close_id=l.current_close_id WHERE l.lane_id=?1",
                    [remote_lane_id],
                    |r| r.get(0),
                )
                .optional()?;
            let close: Option<Value> = close
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| {
                    StorageError::Serialization("a stored lane close is not JSON".into())
                })?;
            let (latest_report, unreadable) = match latest_report_state(conn, &lane)? {
                Ok(report) => (report, false),
                Err(LatestReportUnreadable) => (Value::Null, true),
            };
            let mut state = json!({
                "management_revision": lane.management_revision,
                "brief_revision": lane.brief_revision,
                "request_revision": request_revision(conn, remote_lane_id)?,
                "policy": lane.policy.as_str(),
                "led_by_peer": lane.lead_thread_id.as_deref() == Some(&proxy_thread_id(&relation.peer_id)),
                "started": lane.is_started(),
                "start_blocked_reason": lane.start_blocked_reason,
                "last_activity_at_ns": lane.last_activity_at_ns,
                "latest_report": latest_report,
                "closed": close.map(|c| json!({
                    "close_id": c.get("close_id"),
                    "kind": c.get("kind"),
                    "ready_seq": c.get("ready_seq"),
                })),
                "pending_lead_questions": pending_lead_questions(conn, &lane)?,
            });
            if unreadable {
                state["latest_report_unreadable"] = json!(true);
            }
            state
        }
        None => json!({"deleted": true}),
    };
    Ok(Some(LaneStateRecord {
        remote_lane_id: remote_lane_id.to_owned(),
        ended: relation.ended,
        terminal_seq: relation.terminal_seq,
        state_json: state.to_string(),
    }))
}

/// Current values of the named lanes in one read, as many as fit `max_bytes`; the rest are
/// named in `deferred` for the next request.
pub fn lane_states(
    conn: &Connection,
    peer_id: &str,
    expected_instance: &str,
    remote_lane_ids: &[String],
    max_bytes: u32,
) -> Result<LaneStatesPage, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    require_peer(&tx, peer_id, expected_instance)?;
    let mut page = LaneStatesPage {
        head_seq: head_seq(&tx, peer_id)?,
        lanes: Vec::new(),
        unknown: Vec::new(),
        deferred: Vec::new(),
    };
    let mut bytes = 0_usize;
    for id in remote_lane_ids {
        let owned = relation(&tx, id)?.is_some_and(|r| r.peer_id == peer_id);
        let state = if owned { lane_state(&tx, id)? } else { None };
        let Some(state) = state else {
            page.unknown.push(id.clone());
            continue;
        };
        if !page.lanes.is_empty() && bytes + state.state_json.len() > max_bytes as usize {
            page.deferred.push(id.clone());
            continue;
        }
        bytes += state.state_json.len();
        page.lanes.push(state);
    }
    Ok(page)
}

/// A page of the questions the peer's proxy lead has not answered.
pub fn lead_questions(
    conn: &Connection,
    peer_id: &str,
    expected_instance: &str,
    cursor: Option<crate::lane_delivery::LaneQuestionCursor>,
) -> Result<crate::lane_delivery::LaneQuestionPage, StorageError> {
    require_peer(conn, peer_id, expected_instance)?;
    crate::repo::lane_delivery::questions(conn, &proxy_thread_id(peer_id), cursor)
}

fn code_of(error: &StorageError) -> Option<String> {
    Some(match error {
        StorageError::FederationRejected(code) => (*code).to_owned(),
        StorageError::LaneOperation(reason) => reason.as_str().to_owned(),
        StorageError::LaneManagement(reason) => reason.as_str().to_owned(),
        StorageError::StaleRevision { kind, .. } => format!("stale_{kind}"),
        StorageError::LaneDeliveryConflict(code) => (*code).to_owned(),
        StorageError::QuestionAlreadyAnswered => "already_answered".into(),
        StorageError::QuestionCancelled => "question_cancelled".into(),
        StorageError::LaneNotFound { .. } => "unknown_lane".into(),
        StorageError::LaneConflict(_) => "lane_conflict".into(),
        StorageError::LaneInvalid(_)
        | StorageError::Serialization(_)
        | StorageError::SecretDetected { .. } => "invalid_input".into(),
        _ => return None,
    })
}

fn refused(
    conn: &Connection,
    error: StorageError,
    lane: Option<&str>,
) -> Result<OpOutcome, StorageError> {
    let Some(code) = code_of(&error) else {
        return Err(error);
    };
    let current = match lane {
        Some(lane)
            if !matches!(
                code.as_str(),
                "instance_mismatch" | "unknown_peer" | "peer_mismatch" | "op_id_conflict"
            ) =>
        {
            lane_state(conn, lane)?.map(|s| {
                let state: Value = serde_json::from_str(&s.state_json).unwrap_or(Value::Null);
                json!({"ended": s.ended, "terminal_seq": s.terminal_seq, "state": state})
            })
        }
        _ => None,
    };
    Ok(OpOutcome {
        applied: false,
        code,
        body_json: json!({"current": current}).to_string(),
        replayed: false,
    })
}

enum Replay {
    None,
    Stored(String),
}

fn lookup(conn: &Connection, context: &OpContext) -> Result<Replay, StorageError> {
    let stored: Option<(String, String)> = conn
        .query_row(
            "SELECT request_hash,result_json FROM federation_ops WHERE peer_id=?1 AND op_id=?2",
            params![context.peer_id, context.op_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match stored {
        None => Ok(Replay::None),
        Some((hash, result)) if hash == context.request_hash => Ok(Replay::Stored(result)),
        Some(_) => Err(reject("op_id_conflict")),
    }
}

fn applied(body: &Value, replayed: bool) -> OpOutcome {
    OpOutcome {
        applied: true,
        code: String::new(),
        body_json: body.to_string(),
        replayed,
    }
}

/// Run one operation: fence, replay of a stored result, the effect and the receipt, in one
/// transaction. A refusal leaves nothing behind and is returned as an outcome.
fn run_op<T: Default>(
    conn: &Connection,
    context: &OpContext,
    lane: Option<&str>,
    effect: impl FnOnce(&Transaction<'_>) -> Result<(Value, T), StorageError>,
) -> Result<(OpOutcome, T), StorageError> {
    let tx = tx(conn)?;
    let outcome = (|| {
        require_peer(&tx, &context.peer_id, &context.expected_instance)?;
        if let Replay::Stored(stored) = lookup(&tx, context)? {
            let body = serde_json::from_str(&stored).map_err(|_| {
                StorageError::Serialization("a stored operation result is not JSON".into())
            })?;
            return Ok((applied(&body, true), T::default()));
        }
        let (body, extra) = effect(&tx)?;
        tx.execute(
            "INSERT INTO federation_ops(peer_id,op_id,request_hash,result_json,created_at_ns) VALUES (?1,?2,?3,?4,?5)",
            params![
                context.peer_id,
                context.op_id,
                context.request_hash,
                body.to_string(),
                context.at_ns
            ],
        )?;
        Ok((applied(&body, false), extra))
    })();
    match outcome {
        Ok(done) => {
            tx.commit()?;
            Ok(done)
        }
        Err(error) => {
            drop(tx);
            Ok((refused(conn, error, lane)?, T::default()))
        }
    }
}

/// Open a lane for a peer: its row, its relationship and the receipt in one commit. The
/// runtime starts the root afterwards; a crash in between is recovered like any unstarted lane.
pub fn open_lane(conn: &Connection, open: &FederatedOpen) -> Result<FederatedOpened, StorageError> {
    let new = &open.lane;
    let peer = &open.context.peer_id;
    let (outcome, lane) = run_op(conn, &open.context, None, |tx| {
        if new.origin_thread_id != proxy_thread_id(peer) || new.creation_key != open.context.op_id {
            return Err(reject("peer_mismatch"));
        }
        if !new.brief.report_policy.is_managed() {
            return Err(reject("federation_requires_managed"));
        }
        let creation = crate::repo::lanes::create_in(tx, new)?;
        // A peer never opens a cloud lane; a retry must not adopt one either.
        crate::repo::cloud_environments::bind_in(tx, &creation, None)?;
        tx.execute(
            "INSERT OR IGNORE INTO federation_lanes(remote_lane_id,peer_id,local_lane_id,state) VALUES (?1,?2,?3,'active')",
            params![creation.lane.lane_id, peer, open.local_lane_id],
        )
        .map_err(|_| reject("local_lane_id_taken"))?;
        // No row means the insert was ignored because this peer already uses the local id.
        let bound: Option<String> = tx
            .query_row(
                "SELECT local_lane_id FROM federation_lanes WHERE remote_lane_id=?1 AND peer_id=?2",
                params![creation.lane.lane_id, peer],
                |r| r.get(0),
            )
            .optional()?;
        if bound.as_deref() != Some(open.local_lane_id.as_str()) {
            return Err(reject("local_lane_id_taken"));
        }
        let body = json!({
            "remote_lane_id": creation.lane.lane_id,
            "management_revision": creation.lane.management_revision,
            "brief_revision": creation.lane.brief_revision,
        });
        Ok((body, Some(creation.lane)))
    })?;
    let lane = match lane {
        Some(lane) => Some(lane),
        None if outcome.applied => {
            let body: Value = serde_json::from_str(&outcome.body_json).map_err(|_| {
                StorageError::Serialization("an operation result is not JSON".into())
            })?;
            match body.get("remote_lane_id").and_then(Value::as_str) {
                Some(id) => crate::repo::lanes::get(conn, id)?,
                None => None,
            }
        }
        None => None,
    };
    Ok(FederatedOpened { outcome, lane })
}

pub fn send_instruction(
    conn: &Connection,
    request: &FederatedInstruction,
) -> Result<OpOutcome, StorageError> {
    let peer = &request.context.peer_id;
    let (outcome, ()) = run_op(
        conn,
        &request.context,
        Some(&request.remote_lane_id),
        |tx| {
            active_lane(tx, peer, &request.remote_lane_id)?;
            let result = crate::repo::lane_instructions::apply_in(
                tx,
                &crate::lane_instructions::LaneInstructionRequest {
                    operation_id: request.context.op_id.clone(),
                    lane_id: request.remote_lane_id.clone(),
                    expected_management_revision: request.expected_management_revision,
                    expected_brief_revision: request.expected_brief_revision,
                    action: crate::lane_instructions::LaneInstructionAction::Supplement {
                        message: request.message.clone(),
                    },
                },
                &crate::lane_instructions::LaneInstructionActor {
                    thread_id: proxy_thread_id(peer),
                    root_run_id: external_run_id(peer),
                },
                request.context.at_ns,
                &mut |_| Ok(()),
            )?;
            Ok((
                json!({
                    "instruction_seq": result.instruction_seq,
                    "management_revision": result.accepted_management_revision,
                    "brief_revision": result.brief_revision,
                }),
                (),
            ))
        },
    )?;
    Ok(outcome)
}

pub fn close_lane(
    conn: &Connection,
    request: &FederatedClose,
) -> Result<(OpOutcome, FederatedEffects), StorageError> {
    let peer = &request.context.peer_id;
    run_op(
        conn,
        &request.context,
        Some(&request.remote_lane_id),
        |tx| {
            active_lane(tx, peer, &request.remote_lane_id)?;
            let mut cancelled = Vec::new();
            let result = crate::repo::lane_control::close_lane_in(
                tx,
                crate::lane_control::CloseLane {
                    closer: crate::lane_control::LaneCloser::ExternalLead {
                        proxy_thread_id: proxy_thread_id(peer),
                        peer_id: peer.clone(),
                    },
                    kind: crate::lane_control::LaneCloseKind::LeadClosed,
                    lane_id: request.remote_lane_id.clone(),
                    ready_seq: Some(request.ready_seq),
                    expected_management_revision: request.expected_management_revision,
                    expected_request_revision: request.expected_request_revision,
                    note: request.note.clone(),
                    verification_id: None,
                    at_ns: request.context.at_ns,
                },
                crate::repo::lane_control::CloseArchive::Explicit,
                &mut cancelled,
            )?;
            let body = json!({
                "close_id": result.close_id,
                "ready_seq": result.ready_seq,
                "closed_revision": result.closed_revision,
                "withdrawn_instructions": result.withdrawn_instructions,
            });
            Ok((
                body,
                FederatedEffects {
                    closed: Some(result),
                    cancelled,
                    ..FederatedEffects::default()
                },
            ))
        },
    )
}

pub fn answer_group(
    conn: &Connection,
    request: &FederatedAnswer,
) -> Result<(OpOutcome, FederatedEffects), StorageError> {
    use crate::lane_delivery::{LaneGroupAction, LaneGroupMutation};
    let peer = &request.context.peer_id;
    run_op(
        conn,
        &request.context,
        Some(&request.remote_lane_id),
        |tx| {
            active_lane(tx, peer, &request.remote_lane_id)?;
            let proxy = proxy_thread_id(peer);
            let (action, answered) = match &request.decision {
                FederatedDecision::Answer(answers) => (
                    LaneGroupAction::Answer {
                        answers: answers.clone(),
                        origin: event_bus::AnswerOrigin::LaneLead {
                            run_id: external_run_id(peer),
                            thread_id: proxy.clone(),
                        },
                    },
                    true,
                ),
                FederatedDecision::RouteToUser(note) => {
                    (LaneGroupAction::RouteToUser { note: note.clone() }, false)
                }
            };
            let questions = crate::repo::lane_delivery::mutate_group_in(
                tx,
                LaneGroupMutation {
                    lane_id: request.remote_lane_id.clone(),
                    group_id: request.group_id.clone(),
                    lead_thread_id: proxy,
                    expected_management_revision: request.management_revision,
                    expected_routing_revision: request.routing_revision,
                    operation_id: request.context.op_id.clone(),
                    action,
                    at_ns: request.context.at_ns,
                },
            )?;
            let requester_thread = crate::repo::lane_delivery::routing(
                tx,
                &questions.first().map(|q| q.id.clone()).unwrap_or_default(),
            )?
            .map(|route| route.requester.thread_id);
            let body = json!({
                "group_id": request.group_id,
                "question_ids": questions.iter().map(|q| q.id.clone()).collect::<Vec<_>>(),
                "answered": answered,
            });
            Ok((
                body,
                FederatedEffects {
                    questions,
                    answered,
                    requester_thread,
                    ..FederatedEffects::default()
                },
            ))
        },
    )
}
